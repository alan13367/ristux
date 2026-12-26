#![cfg_attr(not(ristux_ld_host), no_std)]
#![cfg_attr(not(ristux_ld_host), no_main)]
#![allow(unexpected_cfgs)]

extern crate alloc;
#[cfg(not(ristux_ld_host))]
extern crate ristux_userland;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
#[cfg(not(ristux_ld_host))]
use ristux_userland::sys;

#[cfg(not(ristux_ld_host))]
const O_RDONLY: i32 = 0;
#[cfg(not(ristux_ld_host))]
const O_WRONLY: i32 = 1;
#[cfg(not(ristux_ld_host))]
const O_CREAT: i32 = 0o100;
#[cfg(not(ristux_ld_host))]
const O_TRUNC: i32 = 0o1000;

const EI_CLASS_64: u8 = 2;
const EI_DATA_LE: u8 = 1;
const ET_REL: u16 = 1;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 0x3e;
const PT_LOAD: u32 = 1;

const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const STT_FUNC: u8 = 2;
const SYMBOL_SIZE: usize = 24;
const SHT_RELA: u32 = 4;
const SHT_NOBITS: u32 = 8;
const SHT_SYMTAB_SHNDX: u32 = 18;
/// What LLVM calls the sections with frames. Others say that they are ordinary ones.
const SHT_X86_64_UNWIND: u32 = 0x7000_0001;

const SHF_WRITE: u64 = 0x1;
const SHF_ALLOC: u64 = 0x2;
const SHF_EXECINSTR: u64 = 0x4;
const SHF_COMPRESSED: u64 = 0x800;
const SHN_UNDEF: u32 = 0;
/// Numbers of sections from here on have a meaning of their own. In our copy of a symbol they are
/// so high that no section can have them.
const SHN_LORESERVE: u16 = 0xff00;
const SHN_RESERVED: u32 = 0xffff_0000;
const SHN_ABS: u32 = SHN_RESERVED | 0xfff1;
/// The number is elsewhere, because it is too large.
const SHN_XINDEX: u16 = 0xffff;

const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;

const R_X86_64_NONE: u32 = 0;
const R_X86_64_64: u32 = 1;
const R_X86_64_PC32: u32 = 2;
const R_X86_64_GOTPCREL: u32 = 9;
const R_X86_64_32: u32 = 10;
const R_X86_64_32S: u32 = 11;
const R_X86_64_PLT32: u32 = 4;

const PT_GNU_EH_FRAME: u32 = 0x6474_e550;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

const BASE: u64 = 0x4010_0000;
const DYN_BASE: u64 = 0x1000;
const PAGE: u64 = 0x1000;
const DYN_META_MAGIC: &[u8; 8] = b"RISTDYN1";
const DYN_FOOTER_MAGIC: &[u8; 8] = b"RISTEND1";
/// The function of the C library that prepares everything and calls `main`.
const LIBRARY_START: &[u8] = b"ristux_start";
const AR_MAGIC: &[u8; 8] = b"!<arch>\n";
const AR_HEADER_SIZE: usize = 60;

#[derive(Clone, Copy, Eq, PartialEq)]
enum SegmentKind {
    Text,
    Rodata,
    Data,
}

#[derive(Clone, Copy)]
struct Section {
    name_offset: u32,
    typ: u32,
    flags: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    addralign: u64,
    entsize: u64,
    out_addr: u64,
    segment: Option<SegmentKind>,
    live: bool,
    /// Its contents say how to leave functions, and are laid out apart from others.
    has_frames: bool,
}

struct Symbol {
    name: Vec<u8>,
    info: u8,
    shndx: u32,
    value: u64,
    size: u64,
}

struct Object {
    /// For each section those that say what its addresses are.
    relocations: Vec<Vec<usize>>,
    bytes: Vec<u8>,
    sections: Vec<Section>,
    shstrtab: Vec<u8>,
    symbols: Vec<Symbol>,
}

struct Global {
    name: Vec<u8>,
    value: u64,
    weak: bool,
}

#[derive(Default)]
struct Globals {
    list: Vec<Global>,
    places: BTreeMap<Vec<u8>, usize>,
}

impl Globals {
    fn get(&self, name: &[u8]) -> Option<&Global> {
        self.places.get(name).map(|place| &self.list[*place])
    }

    fn add(&mut self, name: &[u8], value: u64, weak: bool) -> Result<(), &'static str> {
        if let Some(place) = self.places.get(name) {
            let existing = &mut self.list[*place];
            if existing.weak && !weak {
                existing.value = value;
                existing.weak = false;
            } else if !existing.weak && !weak {
                return Err("ristux-ld: duplicate global symbol");
            }
            return Ok(());
        }
        self.places.insert(name.to_vec(), self.list.len());
        self.list.push(Global {
            name: name.to_vec(),
            value,
            weak,
        });
        Ok(())
    }
}

/// The program or shared object can say how to leave its functions, which a panic needs. This is
/// where it is.
struct Frames {
    start: u64,
    /// After the last record, there is an empty one.
    end: u64,
    /// The sorted list of functions.
    header: u64,
    count: usize,
}

impl Frames {
    fn header_len(&self) -> u64 {
        12 + 8 * self.count as u64
    }
}

/// What programs call it, like those that other linkers make. It is there only if something asks
/// for it, so a program that ends with a panic does not become larger.
const FRAMES_HEADER: &[u8] = b"__GNU_EH_FRAME_HDR";
const CODE_START: &[u8] = b"__executable_start";
const CODE_END: &[u8] = b"__etext";

struct Segment {
    kind: SegmentKind,
    vaddr: u64,
    offset: u64,
    flags: u32,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LinkMode {
    Executable,
    Shared,
}

struct LinkOptions<'a> {
    mode: LinkMode,
    entry: &'a [u8],
    export_roots: Vec<Vec<u8>>,
    /// Leaves out the names of functions.
    strips_all: bool,
    /// Leaves out debug information.
    strips_debug: bool,
}

struct ArchiveMember {
    object: Option<Object>,
}

#[cfg(not(ristux_ld_host))]
fn write_all(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let n = sys::write(fd, bytes);
        if n <= 0 {
            return false;
        }
        bytes = &bytes[n as usize..];
    }
    true
}

#[cfg(ristux_ld_host)]
fn write_all(fd: i32, bytes: &[u8]) -> bool {
    use std::io::Write;

    match fd {
        1 => std::io::stdout().write_all(bytes).is_ok(),
        2 => std::io::stderr().write_all(bytes).is_ok(),
        _ => false,
    }
}

fn print_err(bytes: &[u8]) {
    let _ = write_all(2, bytes);
    let _ = write_all(2, b"\n");
}

fn print_err_with_bytes(prefix: &[u8], bytes: &[u8]) {
    let _ = write_all(2, prefix);
    let _ = write_all(2, bytes);
    let _ = write_all(2, b"\n");
}

#[cfg(not(ristux_ld_host))]
fn cstr(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(0);
    out
}

#[cfg(not(ristux_ld_host))]
fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    let path = cstr(path);
    let fd = sys::open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = Vec::new();
    buf.resize(64 * 1024, 0);
    loop {
        let n = sys::read(fd as i32, &mut buf);
        if n < 0 {
            let _ = sys::close(fd as i32);
            return None;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = sys::close(fd as i32);
    Some(out)
}

#[cfg(ristux_ld_host)]
fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    std::fs::read(std::str::from_utf8(path).ok()?).ok()
}

#[cfg(not(ristux_ld_host))]
fn write_file(path: &[u8], bytes: &[u8]) -> bool {
    let path = cstr(path);
    let fd = sys::open(path.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o755);
    if fd < 0 {
        return false;
    }
    let ok = write_all(fd as i32, bytes);
    let _ = sys::close(fd as i32);
    ok
}

#[cfg(ristux_ld_host)]
fn write_file(path: &[u8], bytes: &[u8]) -> bool {
    std::fs::write(
        match std::str::from_utf8(path) {
            Ok(path) => path,
            Err(_) => return false,
        },
        bytes,
    )
    .is_ok()
}

fn is_elf_object(bytes: &[u8]) -> bool {
    bytes.get(0..4) == Some(b"\x7fELF")
}

fn trim_ascii_space(mut bytes: &[u8]) -> &[u8] {
    while bytes.first() == Some(&b' ') {
        bytes = &bytes[1..];
    }
    while bytes.last() == Some(&b' ') {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn parse_decimal(bytes: &[u8]) -> Option<usize> {
    let bytes = trim_ascii_space(bytes);
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
    }
    Some(value)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, &'static str> {
    let data = bytes
        .get(offset..offset + 2)
        .ok_or("ristux-ld: truncated ELF field")?;
    Ok(u16::from_le_bytes([data[0], data[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, &'static str> {
    let data = bytes
        .get(offset..offset + 4)
        .ok_or("ristux-ld: truncated ELF field")?;
    Ok(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, &'static str> {
    let data = bytes
        .get(offset..offset + 8)
        .ok_or("ristux-ld: truncated ELF field")?;
    Ok(u64::from_le_bytes([
        data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
    ]))
}

fn push_ar_field(out: &mut Vec<u8>, bytes: &[u8], width: usize) {
    let count = bytes.len().min(width);
    out.extend_from_slice(&bytes[..count]);
    for _ in count..width {
        out.push(b' ');
    }
}

fn push_ar_decimal(out: &mut Vec<u8>, mut value: usize, width: usize) {
    let mut digits = [0u8; 20];
    let mut len = 0usize;
    loop {
        digits[len] = b'0' + (value % 10) as u8;
        value /= 10;
        len += 1;
        if value == 0 {
            break;
        }
    }
    let digit_count = len.min(width);
    for index in (0..digit_count).rev() {
        out.push(digits[index]);
    }
    for _ in digit_count..width {
        out.push(b' ');
    }
}

fn put_u16(out: &mut [u8], offset: usize, value: u16) {
    out[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut [u8], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut [u8], offset: usize, value: u64) {
    out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn align(value: u64, alignment: u64) -> u64 {
    let alignment = alignment.max(1);
    (value + alignment - 1) & !(alignment - 1)
}

fn segment_for(section: &Section) -> Option<SegmentKind> {
    if section.flags & SHF_ALLOC == 0 {
        return None;
    }
    if section.flags & SHF_EXECINSTR != 0 {
        Some(SegmentKind::Text)
    } else if section.flags & SHF_WRITE != 0 {
        Some(SegmentKind::Data)
    } else {
        Some(SegmentKind::Rodata)
    }
}

fn is_loadable_section(section: &Section) -> bool {
    segment_for(section).is_some() && (section.typ == SHT_PROGBITS || section.typ == SHT_NOBITS)
}

fn section_bytes<'a>(object: &'a Object, section: &Section) -> Result<&'a [u8], &'static str> {
    if section.typ == SHT_NOBITS {
        return Ok(&[]);
    }
    let start = section.offset as usize;
    let end = start
        .checked_add(section.size as usize)
        .ok_or("ristux-ld: section range overflow")?;
    object
        .bytes
        .get(start..end)
        .ok_or("ristux-ld: section range outside input")
}

fn parse_object(bytes: Vec<u8>) -> Result<Object, &'static str> {
    if bytes.len() < 64 || bytes.get(0..4) != Some(b"\x7fELF") {
        return Err("ristux-ld: input is not an ELF object");
    }
    if bytes[4] != EI_CLASS_64
        || bytes[5] != EI_DATA_LE
        || read_u16(&bytes, 16)? != ET_REL
        || read_u16(&bytes, 18)? != EM_X86_64
    {
        return Err("ristux-ld: expected ELF64 x86_64 ET_REL input");
    }

    let shoff = read_u64(&bytes, 40)? as usize;
    let shentsize = read_u16(&bytes, 58)? as usize;
    let mut shnum = read_u16(&bytes, 60)? as usize;
    let mut shstrndx = read_u16(&bytes, 62)? as usize;
    if shentsize < 64 {
        return Err("ristux-ld: invalid section header size");
    }
    // With more than 65279 sections, the first header has the numbers.
    if shnum == 0 && shoff != 0 {
        shnum = read_u64(&bytes, shoff.saturating_add(32))? as usize;
    }
    if shstrndx == usize::from(SHN_XINDEX) {
        shstrndx = read_u32(&bytes, shoff.saturating_add(40))? as usize;
    }

    let mut sections = Vec::new();
    for index in 0..shnum {
        let off = shoff
            .checked_add(index * shentsize)
            .ok_or("ristux-ld: section table overflow")?;
        if off + 64 > bytes.len() {
            return Err("ristux-ld: section header outside input");
        }
        sections.push(Section {
            name_offset: read_u32(&bytes, off)?,
            typ: read_u32(&bytes, off + 4)?,
            flags: read_u64(&bytes, off + 8)?,
            offset: read_u64(&bytes, off + 24)?,
            size: read_u64(&bytes, off + 32)?,
            link: read_u32(&bytes, off + 40)?,
            info: read_u32(&bytes, off + 44)?,
            addralign: read_u64(&bytes, off + 48)?,
            entsize: read_u64(&bytes, off + 56)?,
            out_addr: 0,
            segment: None,
            live: false,
            has_frames: false,
        });
    }

    let shstrtab_section = sections
        .get(shstrndx)
        .ok_or("ristux-ld: section-name string table missing")?;
    if shstrtab_section.typ != SHT_STRTAB {
        return Err("ristux-ld: section-name table is not SHT_STRTAB");
    }
    let shstrtab_start = shstrtab_section.offset as usize;
    let shstrtab_end = shstrtab_start
        .checked_add(shstrtab_section.size as usize)
        .ok_or("ristux-ld: section-name table overflow")?;
    let shstrtab = bytes
        .get(shstrtab_start..shstrtab_end)
        .ok_or("ristux-ld: section-name table outside input")?
        .to_vec();

    let mut relocations = Vec::new();
    relocations.resize_with(sections.len(), Vec::new);
    for (index, section) in sections.iter().enumerate() {
        if section.typ == SHT_RELA
            && let Some(found) = relocations.get_mut(section.info as usize)
        {
            found.push(index);
        }
    }
    let mut object = Object {
        bytes,
        relocations,
        sections,
        shstrtab,
        symbols: Vec::new(),
    };
    for index in 0..object.sections.len() {
        if object.sections[index].typ == SHT_SYMTAB {
            parse_symbols(&mut object, index)?;
        }
    }
    Ok(object)
}

fn collect_rustc_metadata(objects: &[Object]) -> Result<Vec<u8>, &'static str> {
    let mut metadata = Vec::new();
    for object in objects {
        for section in &object.sections {
            if strtab_get(&object.shstrtab, section.name_offset) != b".rustc" {
                continue;
            }
            if !metadata.is_empty() {
                return Err("ristux-ld: multiple .rustc metadata sections");
            }
            metadata.extend_from_slice(section_bytes(object, section)?);
        }
    }
    Ok(metadata)
}

fn strtab_get(bytes: &[u8], offset: u32) -> Vec<u8> {
    let start = offset as usize;
    if start >= bytes.len() {
        return Vec::new();
    }
    let end = bytes[start..]
        .iter()
        .position(|byte| *byte == 0)
        .map(|len| start + len)
        .unwrap_or(bytes.len());
    bytes[start..end].to_vec()
}

fn parse_symbols(object: &mut Object, symtab_index: usize) -> Result<(), &'static str> {
    let symtab = object.sections[symtab_index];
    let strtab_index = symtab.link as usize;
    let strtab = *object
        .sections
        .get(strtab_index)
        .ok_or("ristux-ld: symbol string table missing")?;
    if strtab.typ != SHT_STRTAB {
        return Err("ristux-ld: symbol string table is not SHT_STRTAB");
    }
    let strings = section_bytes(object, &strtab)?.to_vec();
    let entsize = symtab.entsize.max(24) as usize;
    let data = section_bytes(object, &symtab)?.to_vec();
    let is_for_large = |section: &&Section| {
        section.typ == SHT_SYMTAB_SHNDX && section.link as usize == symtab_index
    };
    let large = match object.sections.iter().find(is_for_large) {
        Some(section) => section_bytes(object, section)?.to_vec(),
        None => Vec::new(),
    };
    for (index, entry) in data.chunks(entsize).enumerate() {
        if entry.len() < 24 {
            break;
        }
        let shndx = match u16::from_le_bytes([entry[6], entry[7]]) {
            SHN_XINDEX => read_u32(&large, index * 4)?,
            number @ SHN_LORESERVE.. => SHN_RESERVED | u32::from(number),
            number => u32::from(number),
        };
        object.symbols.push(Symbol {
            name: strtab_get(
                &strings,
                u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]),
            ),
            info: entry[4],
            shndx,
            value: u64::from_le_bytes([
                entry[8], entry[9], entry[10], entry[11], entry[12], entry[13], entry[14],
                entry[15],
            ]),
            size: u64::from_le_bytes([
                entry[16], entry[17], entry[18], entry[19], entry[20], entry[21], entry[22],
                entry[23],
            ]),
        });
    }
    Ok(())
}

/// The frames come after all other data that only gets read, one after the other.
fn layout_sections(
    objects: &mut [Object],
    base: u64,
    frame_count: Option<usize>,
) -> Option<Frames> {
    let mut cursor = base;
    cursor = layout_kind(objects, SegmentKind::Text, cursor);
    cursor = align(cursor, PAGE);
    cursor = layout_kind(objects, SegmentKind::Rodata, cursor);
    let frames = frame_count.map(|count| {
        let start = align(cursor, 8);
        let mut end = start;
        let sections = objects.iter_mut().flat_map(|object| &mut object.sections);
        for section in sections.filter(|section| section.has_frames) {
            section.out_addr = end;
            section.segment = Some(SegmentKind::Rodata);
            end += section.size;
        }
        let frames = Frames {
            start,
            end,
            header: align(end + 4, 8),
            count,
        };
        cursor = frames.header + frames.header_len();
        frames
    });
    cursor = align(cursor, PAGE);
    let _ = layout_kind(objects, SegmentKind::Data, cursor);
    frames
}

fn layout_kind(objects: &mut [Object], kind: SegmentKind, mut cursor: u64) -> u64 {
    for object in objects {
        for section in &mut object.sections {
            let Some(section_kind) = segment_for(section) else {
                continue;
            };
            if !section.live
                || section.has_frames
                || section_kind != kind
                || (section.typ != SHT_PROGBITS && section.typ != SHT_NOBITS)
            {
                continue;
            }
            cursor = align(cursor, section.addralign.max(1));
            section.out_addr = cursor;
            section.segment = Some(kind);
            cursor = cursor.saturating_add(section.size);
        }
    }
    cursor
}

fn symbol_value(object: &Object, symbol: &Symbol, globals: &Globals) -> Result<u64, &'static str> {
    if symbol.shndx == SHN_ABS {
        return Ok(symbol.value);
    }
    if symbol.shndx == SHN_UNDEF && symbol.info >> 4 == STB_WEAK {
        return Ok(0);
    }
    if symbol.shndx != SHN_UNDEF {
        let section = object
            .sections
            .get(symbol.shndx as usize)
            .ok_or("ristux-ld: symbol section index outside object")?;
        if section.segment.is_none() {
            return Ok(symbol.value);
        }
        return Ok(section.out_addr.saturating_add(symbol.value));
    }
    if let Some(global) = globals.get(&symbol.name) {
        return Ok(global.value);
    }
    print_err_with_bytes(b"ristux-ld: undefined symbol: ", &symbol.name);
    Err("ristux-ld: undefined symbol")
}

fn symbol_needs_load_bias(symbol: &Symbol) -> bool {
    symbol.shndx != SHN_ABS && !(symbol.shndx == SHN_UNDEF && symbol.info >> 4 == STB_WEAK)
}

fn collect_globals(objects: &[Object]) -> Result<Globals, &'static str> {
    let mut globals = Globals::default();
    let none = Globals::default();
    for object in objects {
        for symbol in &object.symbols {
            let bind = symbol.info >> 4;
            if symbol.name.is_empty()
                || symbol.shndx == SHN_UNDEF
                || (bind != STB_GLOBAL && bind != STB_WEAK)
            {
                continue;
            }
            if symbol.shndx != SHN_ABS {
                let section = object
                    .sections
                    .get(symbol.shndx as usize)
                    .ok_or("ristux-ld: symbol section index outside object")?;
                if !section.live {
                    continue;
                }
            }
            let value = symbol_value(object, symbol, &none)?;
            globals.add(&symbol.name, value, bind == STB_WEAK)?;
        }
    }
    Ok(globals)
}

fn find_entry(globals: &Globals, entry_name: &[u8]) -> Result<u64, &'static str> {
    globals
        .get(entry_name)
        .map(|global| global.value)
        .ok_or("ristux-ld: entry symbol not found")
}

fn has_defined_symbol(objects: &[Object], name: &[u8]) -> bool {
    objects.iter().any(|object| {
        object
            .symbols
            .iter()
            .any(|symbol| symbol.name == name && symbol.shndx != SHN_UNDEF)
    })
}

fn symbol_is_definition(symbol: &Symbol) -> bool {
    let bind = symbol.info >> 4;
    !symbol.name.is_empty() && symbol.shndx != SHN_UNDEF && (bind == STB_GLOBAL || bind == STB_WEAK)
}

fn symbol_is_strong_undefined(symbol: &Symbol) -> bool {
    let bind = symbol.info >> 4;
    !symbol.name.is_empty() && symbol.shndx == SHN_UNDEF && bind != STB_WEAK
}

fn name_set_contains(names: &BTreeSet<Vec<u8>>, name: &[u8]) -> bool {
    names.contains(name)
}

fn insert_name(names: &mut BTreeSet<Vec<u8>>, name: &[u8]) {
    names.insert(name.to_vec());
}

fn collect_defined_names(objects: &[Object]) -> BTreeSet<Vec<u8>> {
    let mut names = BTreeSet::new();
    for object in objects {
        for symbol in &object.symbols {
            if symbol_is_definition(symbol) {
                insert_name(&mut names, &symbol.name);
            }
        }
    }
    names
}

fn object_defines_any(object: &Object, names: &BTreeSet<Vec<u8>>) -> bool {
    object
        .symbols
        .iter()
        .any(|symbol| symbol_is_definition(symbol) && name_set_contains(names, &symbol.name))
}

fn collect_unresolved_names(
    objects: &[Object],
    defined: &BTreeSet<Vec<u8>>,
    roots: &BTreeSet<Vec<u8>>,
) -> Result<BTreeSet<Vec<u8>>, &'static str> {
    let mut unresolved = BTreeSet::new();
    for root in roots {
        if !name_set_contains(defined, root) {
            insert_name(&mut unresolved, root);
        }
    }
    for object in objects {
        for section in &object.sections {
            if section.typ != SHT_RELA {
                continue;
            }
            let target = object
                .sections
                .get(section.info as usize)
                .ok_or("ristux-ld: relocation target section missing")?;
            if !is_loadable_section(target) {
                continue;
            }
            let rela_data = section_bytes(object, section)?;
            for rela in rela_data.chunks(section.entsize.max(24) as usize) {
                if rela.len() < 16 {
                    break;
                }
                let r_info = u64::from_le_bytes([
                    rela[8], rela[9], rela[10], rela[11], rela[12], rela[13], rela[14], rela[15],
                ]);
                let reloc_type = (r_info & 0xffff_ffff) as u32;
                if reloc_type == R_X86_64_NONE {
                    continue;
                }
                let sym_index = (r_info >> 32) as usize;
                let symbol = object
                    .symbols
                    .get(sym_index)
                    .ok_or("ristux-ld: relocation symbol index outside symtab")?;
                if symbol_is_strong_undefined(symbol) && !name_set_contains(defined, &symbol.name) {
                    insert_name(&mut unresolved, &symbol.name);
                }
            }
        }
    }
    Ok(unresolved)
}

fn mark_section(
    objects: &mut [Object],
    object_index: usize,
    section_index: usize,
    work: &mut Vec<(usize, usize)>,
) {
    let Some(section) = objects
        .get_mut(object_index)
        .and_then(|object| object.sections.get_mut(section_index))
    else {
        return;
    };
    if !is_loadable_section(section) || section.live {
        return;
    }
    section.live = true;
    work.push((object_index, section_index));
}

fn collect_defined_symbol_sections(objects: &[Object]) -> BTreeMap<Vec<u8>, (usize, usize, bool)> {
    let mut out = BTreeMap::new();
    for (object_index, object) in objects.iter().enumerate() {
        for symbol in &object.symbols {
            if !symbol_is_definition(symbol) || symbol.shndx == SHN_ABS {
                continue;
            }
            let section_index = symbol.shndx as usize;
            let Some(section) = object.sections.get(section_index) else {
                continue;
            };
            if !is_loadable_section(section) {
                continue;
            }
            let strong = symbol.info >> 4 == STB_GLOBAL;
            match out.get(&symbol.name) {
                Some((_, _, existing_strong)) if *existing_strong || !strong => {}
                _ => {
                    out.insert(symbol.name.clone(), (object_index, section_index, strong));
                }
            }
        }
    }
    out
}

fn mark_symbol_by_name(
    objects: &mut [Object],
    defined_sections: &BTreeMap<Vec<u8>, (usize, usize, bool)>,
    name: &[u8],
    work: &mut Vec<(usize, usize)>,
) {
    if let Some((object_index, section_index, _)) = defined_sections.get(name) {
        mark_section(objects, *object_index, *section_index, work);
    }
}

fn mark_relocation_target(
    objects: &mut [Object],
    defined_sections: &BTreeMap<Vec<u8>, (usize, usize, bool)>,
    source_object_index: usize,
    symbol_index: usize,
    work: &mut Vec<(usize, usize)>,
) -> Result<(), &'static str> {
    let (shndx, info, name) = {
        let symbol = objects
            .get(source_object_index)
            .and_then(|object| object.symbols.get(symbol_index))
            .ok_or("ristux-ld: relocation symbol index outside symtab")?;
        (symbol.shndx, symbol.info, symbol.name.clone())
    };
    if shndx == SHN_ABS {
        return Ok(());
    }
    if shndx != SHN_UNDEF {
        mark_section(objects, source_object_index, shndx as usize, work);
        return Ok(());
    }
    if info >> 4 == STB_WEAK {
        return Ok(());
    }
    mark_symbol_by_name(objects, defined_sections, &name, work);
    Ok(())
}

fn mark_live_sections(objects: &mut [Object], roots: &[Vec<u8>]) -> Result<(), &'static str> {
    let defined_sections = collect_defined_symbol_sections(objects);
    let mut work = Vec::new();
    for root in roots {
        mark_symbol_by_name(objects, &defined_sections, root, &mut work);
    }
    mark_used_sections(objects, &defined_sections, work)
}

/// Marks everything that the sections in `work` refer to.
fn mark_used_sections(
    objects: &mut [Object],
    defined_sections: &BTreeMap<Vec<u8>, (usize, usize, bool)>,
    mut work: Vec<(usize, usize)>,
) -> Result<(), &'static str> {
    while let Some((object_index, live_section_index)) = work.pop() {
        let mut symbol_indices = Vec::new();
        {
            let object = objects
                .get(object_index)
                .ok_or("ristux-ld: live object index outside input")?;
            for index in &object.relocations[live_section_index] {
                let section = &object.sections[*index];
                let rela_data = section_bytes(object, section)?;
                for rela in rela_data.chunks(section.entsize.max(24) as usize) {
                    if rela.len() < 16 {
                        break;
                    }
                    let r_info = u64::from_le_bytes([
                        rela[8], rela[9], rela[10], rela[11], rela[12], rela[13], rela[14],
                        rela[15],
                    ]);
                    if (r_info & 0xffff_ffff) as u32 == R_X86_64_NONE {
                        continue;
                    }
                    symbol_indices.push((r_info >> 32) as usize);
                }
            }
        }
        for symbol_index in symbol_indices {
            mark_relocation_target(
                objects,
                defined_sections,
                object_index,
                symbol_index,
                &mut work,
            )?;
        }
    }
    Ok(())
}

/// A record in a section with frames: either what several functions have in common, or a function.
struct Record {
    start: usize,
    len: usize,
    /// For a function: where the record is with what it has in common with others.
    common: Option<usize>,
    is_kept: bool,
}

/// The frames of an object, while it is not clear yet which of them are needed.
struct FrameSection {
    object: usize,
    section: usize,
    /// The section that says what the addresses in the records are.
    relocations: usize,
    records: Vec<Record>,
}

/// An entry of a section with relocations: where it applies, and to which symbol.
fn relocation_at(bytes: &[u8], at: usize) -> Result<(usize, usize), &'static str> {
    let symbol = read_u64(bytes, at + 8)? >> 32;
    Ok((read_u64(bytes, at)? as usize, symbol as usize))
}

fn find_frame_sections(objects: &[Object]) -> Result<Vec<FrameSection>, &'static str> {
    let mut found = Vec::new();
    for (object_index, object) in objects.iter().enumerate() {
        for (index, section) in object.sections.iter().enumerate() {
            let is_kind = section.typ == SHT_PROGBITS || section.typ == SHT_X86_64_UNWIND;
            if !is_kind || strtab_get(&object.shstrtab, section.name_offset) != b".eh_frame" {
                continue;
            }
            let is_for_it = |other: &Section| other.typ == SHT_RELA && other.info as usize == index;
            let Some(relocations) = object.sections.iter().position(is_for_it) else {
                continue;
            };
            let data = section_bytes(object, section)?;
            let mut records = Vec::new();
            let mut start = 0;
            while start + 8 <= data.len() {
                let len = read_u32(data, start)? as usize;
                if len == 0 {
                    break;
                }
                let end = start + 4 + len;
                if len % 4 != 0 || end > data.len() {
                    return Err("ristux-ld: damaged record in .eh_frame");
                }
                let back = read_u32(data, start + 4)? as usize;
                let common = match back {
                    0 => None,
                    _ => Some(
                        (start + 4)
                            .checked_sub(back)
                            .ok_or("ristux-ld: damaged .eh_frame")?,
                    ),
                };
                records.push(Record {
                    start,
                    len: 4 + len,
                    common,
                    is_kept: false,
                });
                start = end;
            }
            found.push(FrameSection {
                object: object_index,
                section: index,
                relocations,
                records,
            });
        }
    }
    Ok(found)
}

/// Finds the frames of all functions that are used, and marks what they need, such as the tables
/// that say where to go on after a panic. That can be more functions, with frames of their own.
/// Returns how many functions there are.
fn keep_frames(objects: &mut [Object]) -> Result<usize, &'static str> {
    let defined_sections = collect_defined_symbol_sections(objects);
    let mut sections = find_frame_sections(objects)?;
    loop {
        let mut work = Vec::new();
        for frames in &mut sections {
            // In the order of their places: where each applies, and to which symbol.
            let object = &objects[frames.object];
            let relocations = object.sections[frames.relocations];
            let data = section_bytes(object, &relocations)?;
            let mut places = Vec::new();
            for at in (0..data.len()).step_by(24) {
                places.push(relocation_at(data, at)?);
            }
            places.sort_unstable();
            let between = |start: usize, len: usize| {
                let first = places.partition_point(|(place, _)| *place < start);
                let end = places.partition_point(|(place, _)| *place < start + len);
                &places[first..end]
            };
            let mut symbols = Vec::new();
            for index in 0..frames.records.len() {
                let record = &frames.records[index];
                let Some(common) = record.common.filter(|_| !record.is_kept) else {
                    continue;
                };
                let of_record = between(record.start, record.len);
                // The first one is the address of the function.
                let function = of_record
                    .iter()
                    .find(|(place, _)| *place == record.start + 8)
                    .and_then(|(_, symbol)| object.symbols.get(*symbol));
                let is_live = function
                    .and_then(|symbol| object.sections.get(symbol.shndx as usize))
                    .is_some_and(|section| section.live && symbol_is_here(function));
                if !is_live {
                    continue;
                }
                symbols.extend(of_record.iter().map(|(_, symbol)| *symbol));
                let first = frames
                    .records
                    .binary_search_by_key(&common, |record| record.start)
                    .map_err(|_| "ristux-ld: damaged .eh_frame")?;
                if !frames.records[first].is_kept {
                    let record = &mut frames.records[first];
                    record.is_kept = true;
                    let of_common = between(record.start, record.len);
                    symbols.extend(of_common.iter().map(|(_, symbol)| *symbol));
                }
                frames.records[index].is_kept = true;
            }
            for symbol in symbols {
                mark_relocation_target(
                    objects,
                    &defined_sections,
                    frames.object,
                    symbol,
                    &mut work,
                )?;
            }
        }
        if work.is_empty() {
            break;
        }
        mark_used_sections(objects, &defined_sections, work)?;
    }
    let mut count = 0;
    for frames in &sections {
        count += put_frames(&mut objects[frames.object], frames)?;
    }
    Ok(count)
}

fn symbol_is_here(symbol: Option<&Symbol>) -> bool {
    symbol.is_some_and(|symbol| symbol.shndx != SHN_UNDEF && symbol.shndx != SHN_ABS)
}

/// Replaces the frames of an object with those that are kept.
fn put_frames(object: &mut Object, frames: &FrameSection) -> Result<usize, &'static str> {
    let old = section_bytes(object, &object.sections[frames.section])?;
    let old_relocations = section_bytes(object, &object.sections[frames.relocations])?;
    let mut data = Vec::new();
    let mut count = 0;
    // Where records were, and where they are now.
    let mut moved = Vec::new();
    for record in frames.records.iter().filter(|record| record.is_kept) {
        let start = data.len();
        data.extend_from_slice(&old[record.start..record.start + record.len]);
        if let Some(common) = record.common {
            // It says how far back the other one is, which comes first.
            let place = moved.partition_point(|(old, _, _)| *old < common);
            let (_, new, _) = moved.get(place).ok_or("ristux-ld: damaged .eh_frame")?;
            put_u32(&mut data, start + 4, (start + 4 - new) as u32);
            count += 1;
        }
        moved.push((record.start, start, record.len));
    }
    let mut relocations = Vec::new();
    for at in (0..old_relocations.len()).step_by(24) {
        let (place, _) = relocation_at(old_relocations, at)?;
        let index = moved.partition_point(|(old, _, _)| *old <= place);
        let Some((old, new, len)) = index.checked_sub(1).map(|index| moved[index]) else {
            continue;
        };
        if place < old + len {
            let start = relocations.len();
            relocations.extend_from_slice(&old_relocations[at..at + 24]);
            put_u64(&mut relocations, start, (place - old + new) as u64);
        }
    }
    for (index, bytes) in [(frames.section, data), (frames.relocations, relocations)] {
        let section = &mut object.sections[index];
        section.offset = object.bytes.len() as u64;
        section.size = bytes.len() as u64;
        object.bytes.extend_from_slice(&bytes);
    }
    let section = &mut object.sections[frames.section];
    section.typ = SHT_PROGBITS;
    section.live = true;
    section.has_frames = true;
    Ok(count)
}

/// How a record writes the address of its function.
fn address_format(common: &[u8]) -> Result<u8, &'static str> {
    const DAMAGED: &str = "ristux-ld: damaged record in .eh_frame";
    let text_end = common.iter().skip(9).position(|byte| *byte == 0);
    let text_end = 9 + text_end.ok_or(DAMAGED)?;
    let text = &common[9..text_end];
    if text.first() != Some(&b'z') {
        return Ok(0);
    }
    let mut at = text_end + 1;
    let mut skip_number = |common: &[u8]| {
        while common.get(at).is_some_and(|byte| byte & 0x80 != 0) {
            at += 1;
        }
        at += 1;
    };
    // The steps of code and data, the register with the return address, and the length.
    (0..4).for_each(|_| skip_number(common));
    let read = |at: usize| common.get(at).copied().ok_or(DAMAGED);
    for letter in &text[1..] {
        match letter {
            b'R' => return read(at),
            b'L' => at += 1,
            b'P' => {
                at += match read(at)? & 0xf {
                    0x0 | 0x4 | 0xc => 9,
                    0x3 | 0xb => 5,
                    _ => return Err(DAMAGED),
                }
            }
            _ => {}
        }
    }
    Ok(0)
}

/// Writes the list in which the frame of an address is found quickly.
fn write_frame_header(segment: &mut Segment, frames: &Frames) -> Result<(), &'static str> {
    let place = |address: u64| (address - segment.vaddr) as usize;
    let data = &segment.bytes;
    let (mut at, end) = (place(frames.start), place(frames.end));
    let mut found = Vec::new();
    while at < end {
        let len = read_u32(data, at)? as usize;
        let back = read_u32(data, at + 4)? as usize;
        if back != 0 {
            let common = at + 4 - back;
            let common_len = 4 + read_u32(data, common)? as usize;
            let address = segment.vaddr + at as u64 + 8;
            let function = match address_format(&data[common..common + common_len])? {
                0x1b => address.wrapping_add_signed(i64::from(read_u32(data, at + 8)? as i32)),
                0x00 | 0x04 | 0x0c => read_u64(data, at + 8)?,
                0x03 | 0x0b => u64::from(read_u32(data, at + 8)?),
                _ => return Err("ristux-ld: unknown kind of address in .eh_frame"),
            };
            found.push((function, address - 8));
        }
        at += 4 + len;
    }
    found.sort_unstable();
    let header = place(frames.header);
    let out = &mut segment.bytes;
    // The version, and how the numbers are written: relative to their place, as such, and relative
    // to this header.
    out[header..header + 4].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);
    let relative = |to: u64, from: u64| to.wrapping_sub(from) as u32;
    put_u32(out, header + 4, relative(frames.start, frames.header + 4));
    put_u32(out, header + 8, found.len() as u32);
    for (index, (function, record)) in found.into_iter().enumerate() {
        let entry = header + 12 + index * 8;
        put_u32(out, entry, relative(function, frames.header));
        put_u32(out, entry + 4, relative(record, frames.header));
    }
    Ok(())
}

/// Whether something that is used refers to this symbol, which no object has.
fn is_wanted(objects: &[Object], name: &[u8]) -> Result<bool, &'static str> {
    for object in objects {
        let has_name = |symbol: &Symbol| symbol.shndx == SHN_UNDEF && symbol.name == name;
        let Some(wanted) = object.symbols.iter().position(has_name) else {
            continue;
        };
        for section in &object.sections {
            let is_used = object
                .sections
                .get(section.info as usize)
                .is_some_and(|section| section.live);
            if section.typ != SHT_RELA || !is_used {
                continue;
            }
            let data = section_bytes(object, section)?;
            for at in (0..data.len()).step_by(24) {
                if relocation_at(data, at)?.1 == wanted {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn segment_bounds(objects: &[Object], kind: SegmentKind) -> Option<(u64, u64)> {
    let mut start = u64::MAX;
    let mut end = 0u64;
    for object in objects {
        for section in &object.sections {
            if section.segment == Some(kind) {
                start = start.min(section.out_addr);
                end = end.max(section.out_addr.saturating_add(section.size));
            }
        }
    }
    if start == u64::MAX {
        None
    } else {
        Some((start, end))
    }
}

fn build_segments(
    objects: &[Object],
    frames: Option<&Frames>,
) -> Result<Vec<Segment>, &'static str> {
    let mut segments = Vec::new();
    for (kind, flags) in [
        (SegmentKind::Text, PF_R | PF_X),
        (SegmentKind::Rodata, PF_R),
        (SegmentKind::Data, PF_R | PF_W),
    ] {
        let Some((start, mut end)) = segment_bounds(objects, kind) else {
            continue;
        };
        if let Some(frames) = frames.filter(|_| kind == SegmentKind::Rodata) {
            end = frames.header + frames.header_len();
        }
        let mut bytes = Vec::new();
        bytes.resize((end - start) as usize, 0);
        for object in objects {
            for section in &object.sections {
                if section.segment != Some(kind) || section.typ == SHT_NOBITS {
                    continue;
                }
                let src = section_bytes(object, section)?;
                let dst = (section.out_addr - start) as usize;
                bytes[dst..dst + src.len()].copy_from_slice(src);
            }
        }
        segments.push(Segment {
            kind,
            vaddr: start,
            offset: 0,
            flags,
            bytes,
        });
    }
    Ok(segments)
}

fn report_undefined_symbols(objects: &[Object], globals: &Globals) -> Result<(), &'static str> {
    let mut undefined = BTreeSet::new();
    for object in objects {
        for section in &object.sections {
            if section.typ != SHT_RELA {
                continue;
            }
            let target = object
                .sections
                .get(section.info as usize)
                .ok_or("ristux-ld: relocation target section missing")?;
            if target.segment.is_none() {
                continue;
            }
            let rela_data = section_bytes(object, section)?;
            for rela in rela_data.chunks(section.entsize.max(24) as usize) {
                if rela.len() < 16 {
                    break;
                }
                let r_info = u64::from_le_bytes([
                    rela[8], rela[9], rela[10], rela[11], rela[12], rela[13], rela[14], rela[15],
                ]);
                if (r_info & 0xffff_ffff) as u32 == R_X86_64_NONE {
                    continue;
                }
                let symbol = object
                    .symbols
                    .get((r_info >> 32) as usize)
                    .ok_or("ristux-ld: relocation symbol index outside symtab")?;
                if symbol_is_strong_undefined(symbol) && globals.get(&symbol.name).is_none() {
                    insert_name(&mut undefined, &symbol.name);
                }
            }
        }
    }
    if undefined.is_empty() {
        return Ok(());
    }
    for name in &undefined {
        print_err_with_bytes(b"ristux-ld: undefined symbol: ", name);
    }
    Err("ristux-ld: undefined symbols")
}

fn segment_mut(segments: &mut [Segment], kind: SegmentKind) -> Option<&mut Segment> {
    segments.iter_mut().find(|segment| segment.kind == kind)
}

fn ensure_data_segment(segments: &mut Vec<Segment>, base: u64) -> usize {
    if let Some(index) = segments
        .iter()
        .position(|segment| segment.kind == SegmentKind::Data)
    {
        return index;
    }
    let mut vaddr = base;
    for segment in segments.iter() {
        vaddr = vaddr.max(segment.vaddr.saturating_add(segment.bytes.len() as u64));
    }
    segments.push(Segment {
        kind: SegmentKind::Data,
        vaddr: align(vaddr, PAGE),
        offset: 0,
        flags: PF_R | PF_W,
        bytes: Vec::new(),
    });
    segments.len() - 1
}

fn append_static_got_entry(segments: &mut Vec<Segment>, value: u64, base: u64) -> (u64, u64) {
    let index = ensure_data_segment(segments, base);
    let segment = &mut segments[index];
    let aligned_len = align(segment.bytes.len() as u64, 8) as usize;
    segment.bytes.resize(aligned_len, 0);
    let addr = segment.vaddr.saturating_add(segment.bytes.len() as u64);
    segment.bytes.extend_from_slice(&value.to_le_bytes());
    (addr, addr)
}

fn apply_relocations(
    objects: &[Object],
    globals: &Globals,
    segments: &mut Vec<Segment>,
    mode: LinkMode,
    base: u64,
) -> Result<Vec<u64>, &'static str> {
    let mut runtime_relocations = Vec::new();
    for object in objects {
        for section in &object.sections {
            if section.typ != SHT_RELA {
                continue;
            }
            let target_index = section.info as usize;
            let target = *object
                .sections
                .get(target_index)
                .ok_or("ristux-ld: relocation target section missing")?;
            let Some(target_segment_kind) = target.segment else {
                continue;
            };
            let rela_data = section_bytes(object, section)?;
            for rela in rela_data.chunks(section.entsize.max(24) as usize) {
                if rela.len() < 24 {
                    break;
                }
                let r_offset = u64::from_le_bytes([
                    rela[0], rela[1], rela[2], rela[3], rela[4], rela[5], rela[6], rela[7],
                ]);
                let r_info = u64::from_le_bytes([
                    rela[8], rela[9], rela[10], rela[11], rela[12], rela[13], rela[14], rela[15],
                ]);
                let addend = i64::from_le_bytes([
                    rela[16], rela[17], rela[18], rela[19], rela[20], rela[21], rela[22], rela[23],
                ]);
                let reloc_type = (r_info & 0xffff_ffff) as u32;
                if reloc_type == R_X86_64_NONE {
                    continue;
                }
                let sym_index = (r_info >> 32) as usize;
                let symbol = object
                    .symbols
                    .get(sym_index)
                    .ok_or("ristux-ld: relocation symbol index outside symtab")?;
                let s = symbol_value(object, symbol, globals)?;
                let reloc_base = if reloc_type == R_X86_64_GOTPCREL {
                    let (got_addr, got_relocation) = append_static_got_entry(segments, s, base);
                    if mode == LinkMode::Shared && symbol_needs_load_bias(symbol) {
                        runtime_relocations.push(got_relocation);
                    }
                    got_addr
                } else {
                    s
                } as i128;
                let a = addend as i128;
                let p = target.out_addr.saturating_add(r_offset) as i128;
                let value = match reloc_type {
                    R_X86_64_64 => reloc_base + a,
                    R_X86_64_PC32 | R_X86_64_PLT32 | R_X86_64_GOTPCREL => reloc_base + a - p,
                    R_X86_64_32 | R_X86_64_32S => reloc_base + a,
                    _ => return Err("ristux-ld: unsupported relocation type"),
                };
                if mode == LinkMode::Shared
                    && matches!(reloc_type, R_X86_64_32 | R_X86_64_32S)
                    && symbol_needs_load_bias(symbol)
                {
                    return Err("ristux-ld: absolute 32-bit relocation in shared object");
                }
                let segment = segment_mut(segments, target_segment_kind)
                    .ok_or("ristux-ld: relocation output segment missing")?;
                let patch = (target.out_addr - segment.vaddr + r_offset) as usize;
                match reloc_type {
                    R_X86_64_64 => {
                        let bytes = segment
                            .bytes
                            .get_mut(patch..patch + 8)
                            .ok_or("ristux-ld: relocation patch outside segment")?;
                        bytes.copy_from_slice(&(value as i64 as u64).to_le_bytes());
                        if mode == LinkMode::Shared && symbol_needs_load_bias(symbol) {
                            runtime_relocations.push(target.out_addr.saturating_add(r_offset));
                        }
                    }
                    R_X86_64_PC32 | R_X86_64_PLT32 | R_X86_64_GOTPCREL | R_X86_64_32
                    | R_X86_64_32S => {
                        let bytes = segment
                            .bytes
                            .get_mut(patch..patch + 4)
                            .ok_or("ristux-ld: relocation patch outside segment")?;
                        bytes.copy_from_slice(&(value as i32).to_le_bytes());
                    }
                    _ => {}
                }
            }
        }
    }
    runtime_relocations.sort_unstable();
    runtime_relocations.dedup();
    Ok(runtime_relocations)
}

fn append_dynamic_metadata(out: &mut Vec<u8>, relocations: &[u64], globals: &[Global]) {
    let metadata_offset = out.len() as u64;
    out.extend_from_slice(DYN_META_MAGIC);
    push_u64(out, relocations.len() as u64);
    push_u64(out, globals.len() as u64);
    for relocation in relocations {
        push_u64(out, *relocation);
    }
    for global in globals {
        push_u64(out, global.value);
        push_u32(out, global.name.len() as u32);
        out.extend_from_slice(&global.name);
    }
    push_u64(out, metadata_offset);
    out.extend_from_slice(DYN_FOOTER_MAGIC);
}

fn write_elf(
    segments: &mut [Segment],
    entry: u64,
    mode: LinkMode,
    relocations: &[u64],
    globals: &[Global],
    rustc_metadata: &[u8],
    frames: Option<&Frames>,
) -> Vec<u8> {
    let phnum = segments.len() + usize::from(frames.is_some());
    let mut offset = align(64 + (phnum as u64) * 56, PAGE);
    for segment in segments.iter_mut() {
        offset = align(offset, PAGE);
        segment.offset = offset;
        offset = offset.saturating_add(segment.bytes.len() as u64);
    }

    let mut out = Vec::new();
    out.resize(offset as usize, 0);
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = EI_CLASS_64;
    out[5] = EI_DATA_LE;
    out[6] = 1;
    out[7] = 0;
    put_u16(
        &mut out,
        16,
        if mode == LinkMode::Shared {
            ET_DYN
        } else {
            ET_EXEC
        },
    );
    put_u16(&mut out, 18, EM_X86_64);
    put_u32(&mut out, 20, 1);
    put_u64(&mut out, 24, entry);
    put_u64(&mut out, 32, 64);
    put_u64(&mut out, 40, 0);
    put_u32(&mut out, 48, 0);
    put_u16(&mut out, 52, 64);
    put_u16(&mut out, 54, 56);
    put_u16(&mut out, 56, phnum as u16);
    put_u16(&mut out, 58, 0);
    put_u16(&mut out, 60, 0);
    put_u16(&mut out, 62, 0);

    for (index, segment) in segments.iter().enumerate() {
        let ph = 64 + index * 56;
        put_u32(&mut out, ph, PT_LOAD);
        put_u32(&mut out, ph + 4, segment.flags);
        put_u64(&mut out, ph + 8, segment.offset);
        put_u64(&mut out, ph + 16, segment.vaddr);
        put_u64(&mut out, ph + 24, segment.vaddr);
        put_u64(&mut out, ph + 32, segment.bytes.len() as u64);
        put_u64(&mut out, ph + 40, segment.bytes.len() as u64);
        put_u64(&mut out, ph + 48, PAGE);
        let start = segment.offset as usize;
        let end = start + segment.bytes.len();
        out[start..end].copy_from_slice(&segment.bytes);
    }
    let rodata = segments
        .iter()
        .find(|segment| segment.kind == SegmentKind::Rodata);
    if let (Some(frames), Some(rodata)) = (frames, rodata) {
        let ph = 64 + segments.len() * 56;
        put_u32(&mut out, ph, PT_GNU_EH_FRAME);
        put_u32(&mut out, ph + 4, PF_R);
        put_u64(
            &mut out,
            ph + 8,
            rodata.offset + frames.header - rodata.vaddr,
        );
        put_u64(&mut out, ph + 16, frames.header);
        put_u64(&mut out, ph + 24, frames.header);
        put_u64(&mut out, ph + 32, frames.header_len());
        put_u64(&mut out, ph + 40, frames.header_len());
        put_u64(&mut out, ph + 48, 4);
    }
    if mode == LinkMode::Shared && !rustc_metadata.is_empty() {
        let rustc_offset = align(out.len() as u64, 8) as usize;
        out.resize(rustc_offset, 0);
        out.extend_from_slice(rustc_metadata);
        let shstrtab = b"\0.rustc\0.shstrtab\0";
        let shstrtab_offset = out.len();
        out.extend_from_slice(shstrtab);
        let shoff = align(out.len() as u64, 8);
        out.resize(shoff as usize + 3 * 64, 0);
        put_u64(&mut out, 40, shoff);
        put_u16(&mut out, 58, 64);
        put_u16(&mut out, 60, 3);
        put_u16(&mut out, 62, 2);
        write_shdr(
            &mut out,
            shoff,
            1,
            1,
            SHT_PROGBITS,
            0,
            rustc_offset as u64,
            rustc_metadata.len() as u64,
            0,
            0,
            8,
            0,
        );
        write_shdr(
            &mut out,
            shoff,
            2,
            8,
            SHT_STRTAB,
            0,
            shstrtab_offset as u64,
            shstrtab.len() as u64,
            0,
            0,
            1,
            0,
        );
    }
    if mode == LinkMode::Shared {
        append_dynamic_metadata(&mut out, relocations, globals);
    }
    out
}

/// Information for debuggers and backtraces, such as the lines of functions: the names of the
/// sections, and their contents.
type DebugSections = Vec<(Vec<u8>, Vec<u8>)>;

/// Puts the sections with the same name from all objects together.
fn collect_debug_sections(
    objects: &[Object],
    globals: &Globals,
) -> Result<DebugSections, &'static str> {
    let mut found: DebugSections = Vec::new();
    // For each section of an object, the one that it is in now, and where.
    let mut places: Vec<BTreeMap<usize, (usize, usize)>> = Vec::new();
    for object in objects {
        let mut own = BTreeMap::new();
        for (index, section) in object.sections.iter().enumerate() {
            let name = strtab_get(&object.shstrtab, section.name_offset);
            let is_wanted = name.starts_with(b".debug_")
                && section.typ == SHT_PROGBITS
                && section.flags & (SHF_ALLOC | SHF_COMPRESSED) == 0;
            if !is_wanted {
                continue;
            }
            let output = match found.iter().position(|(other, _)| *other == name) {
                Some(output) => output,
                None => {
                    found.push((name, Vec::new()));
                    found.len() - 1
                }
            };
            let bytes = &mut found[output].1;
            bytes.resize(align(bytes.len() as u64, section.addralign) as usize, 0);
            own.insert(index, (output, bytes.len()));
            bytes.extend_from_slice(section_bytes(object, section)?);
        }
        places.push(own);
    }
    for (object, own) in objects.iter().zip(&places) {
        for section in &object.sections {
            let Some((output, base)) = own.get(&(section.info as usize)).copied() else {
                continue;
            };
            if section.typ != SHT_RELA {
                continue;
            }
            let (name, bytes) = &mut found[output];
            // A pair of zeros ends such a list, so what is not in the program is at 1 there.
            let nowhere = u64::from(name == b".debug_ranges" || name == b".debug_loc");
            let data = section_bytes(object, section)?;
            for at in (0..data.len()).step_by(24) {
                let (place, symbol) = relocation_at(data, at)?;
                let symbol = object
                    .symbols
                    .get(symbol)
                    .ok_or("ristux-ld: relocation symbol index outside symtab")?;
                let addend = read_u64(data, at + 16)?;
                let target = object.sections.get(symbol.shndx as usize);
                let value = if let Some((_, base)) = own.get(&(symbol.shndx as usize)) {
                    (*base as u64 + symbol.value).wrapping_add(addend)
                } else if symbol.shndx == SHN_ABS {
                    symbol.value.wrapping_add(addend)
                } else if symbol.shndx == SHN_UNDEF {
                    let global = globals.get(&symbol.name);
                    global.map_or(nowhere, |global| global.value.wrapping_add(addend))
                } else {
                    let address = |section: &Section| section.out_addr + symbol.value;
                    target
                        .filter(|section| section.live && section.segment.is_some())
                        .map_or(nowhere, |section| address(section).wrapping_add(addend))
                };
                let len = match read_u32(data, at + 8)? {
                    R_X86_64_64 => 8,
                    R_X86_64_32 | R_X86_64_32S => 4,
                    R_X86_64_NONE => continue,
                    _ => return Err("ristux-ld: unsupported relocation in debug information"),
                };
                bytes
                    .get_mut(base + place..base + place + len)
                    .ok_or("ristux-ld: relocation outside of debug information")?
                    .copy_from_slice(&value.to_le_bytes()[..len]);
            }
        }
    }
    Ok(found)
}

/// Adds the names of the functions, so that a crash can be explained, and debug information.
fn append_symbols(
    out: &mut Vec<u8>,
    objects: &[Object],
    segments: &[Segment],
    debug: &DebugSections,
) {
    let Some(text) = segments
        .iter()
        .find(|segment| segment.kind == SegmentKind::Text)
    else {
        return;
    };
    // The first symbol and the first name are empty.
    let mut symbols = Vec::new();
    symbols.resize(SYMBOL_SIZE, 0);
    let mut strings = Vec::new();
    strings.push(0);
    for object in objects {
        for symbol in &object.symbols {
            let Some(section) = object.sections.get(symbol.shndx as usize) else {
                continue;
            };
            let is_function = symbol.info & 0xf == STT_FUNC && !symbol.name.is_empty();
            if !is_function || !section.live || section.segment != Some(SegmentKind::Text) {
                continue;
            }
            let at = symbols.len();
            symbols.resize(at + SYMBOL_SIZE, 0);
            put_u32(&mut symbols, at, strings.len() as u32);
            // All of them are local, because nothing is linked with a program.
            symbols[at + 4] = STT_FUNC;
            put_u16(&mut symbols, at + 6, 1);
            put_u64(&mut symbols, at + 8, section.out_addr + symbol.value);
            put_u64(&mut symbols, at + 16, symbol.size);
            strings.extend_from_slice(&symbol.name);
            strings.push(0);
        }
    }
    const SYMTAB: usize = 2;
    const STRTAB: u32 = 3;
    const NAMES: usize = 4;
    let mut names = b"\0.text\0.symtab\0.strtab\0.shstrtab\0".to_vec();
    let count = NAMES + 1 + debug.len();
    // For each section: its name, its type, and where it is.
    let mut sections = Vec::new();
    sections.push((0, 0, 0, 0));
    sections.push((1, SHT_PROGBITS, text.offset, text.bytes.len() as u64));
    let mut debug_names = Vec::new();
    for (name, _) in debug {
        debug_names.push(names.len() as u32);
        names.extend_from_slice(name);
        names.push(0);
    }
    let mut append = |name: u32, kind: u32, bytes: &[u8]| {
        let at = align(out.len() as u64, 8);
        out.resize(at as usize, 0);
        out.extend_from_slice(bytes);
        sections.push((name, kind, at, bytes.len() as u64));
    };
    append(7, SHT_SYMTAB, &symbols);
    append(15, SHT_STRTAB, &strings);
    append(23, SHT_STRTAB, &names);
    for (name, (_, bytes)) in debug_names.into_iter().zip(debug) {
        append(name, SHT_PROGBITS, bytes);
    }
    let headers = align(out.len() as u64, 8);
    out.resize(headers as usize + count * 64, 0);
    put_u64(out, 40, headers);
    put_u16(out, 58, 64);
    put_u16(out, 60, count as u16);
    put_u16(out, 62, NAMES as u16);
    for (index, (name, kind, at, len)) in sections.into_iter().enumerate().skip(1) {
        let (flags, link, info, alignment, entry) = match index {
            1 => (SHF_ALLOC | SHF_EXECINSTR, 0, 0, 16, 0),
            SYMTAB => (0, STRTAB, (symbols.len() / SYMBOL_SIZE) as u32, 8, 24),
            _ => (0, 0, 0, 1, 0),
        };
        write_shdr(
            out, headers, index, name, kind, flags, at, len, link, info, alignment, entry,
        );
    }
    put_u64(out, headers as usize + 64 + 16, text.vaddr);
}

fn archive_member_payload<'a>(name: &[u8], data: &'a [u8]) -> Result<&'a [u8], &'static str> {
    if name.starts_with(b"#1/") {
        let name_len =
            parse_decimal(&name[3..]).ok_or("ristux-ld: invalid BSD archive name length")?;
        return data
            .get(name_len..)
            .ok_or("ristux-ld: archive member name exceeds payload");
    }
    Ok(data)
}

fn parse_archive_members(bytes: &[u8], out: &mut Vec<ArchiveMember>) -> Result<(), &'static str> {
    if bytes.get(0..AR_MAGIC.len()) != Some(AR_MAGIC) {
        return Err("ristux-ld: input is not an archive");
    }
    let mut offset = AR_MAGIC.len();
    let mut extracted = 0usize;
    while offset < bytes.len() {
        let header = bytes
            .get(offset..offset + AR_HEADER_SIZE)
            .ok_or("ristux-ld: truncated archive member header")?;
        if header.get(58..60) != Some(b"`\n") {
            return Err("ristux-ld: invalid archive member header");
        }
        let name = trim_ascii_space(&header[0..16]);
        let size =
            parse_decimal(&header[48..58]).ok_or("ristux-ld: invalid archive member size")?;
        offset = offset
            .checked_add(AR_HEADER_SIZE)
            .ok_or("ristux-ld: archive offset overflow")?;
        let end = offset
            .checked_add(size)
            .ok_or("ristux-ld: archive member size overflow")?;
        let data = bytes
            .get(offset..end)
            .ok_or("ristux-ld: archive member outside input")?;
        let payload = archive_member_payload(name, data)?;
        if is_elf_object(payload) {
            out.push(ArchiveMember {
                object: Some(parse_object(payload.to_vec())?),
            });
            extracted += 1;
        }
        offset = end + (size & 1);
    }
    if extracted == 0 {
        return Err("ristux-ld: archive contains no ELF64 object members");
    }
    Ok(())
}

fn select_link_objects(
    inputs: Vec<Vec<u8>>,
    requested_roots: &[Vec<u8>],
    needs_start: bool,
) -> Result<(Vec<Object>, Vec<Vec<u8>>), &'static str> {
    let mut objects = Vec::new();
    let mut archive_members = Vec::new();
    for input in inputs {
        if input.get(0..AR_MAGIC.len()) == Some(AR_MAGIC) {
            parse_archive_members(&input, &mut archive_members)?;
        } else {
            objects.push(parse_object(input)?);
        }
    }
    if objects.is_empty() && archive_members.is_empty() {
        return Err("ristux-ld: no linkable object inputs");
    }

    let mut roots = BTreeSet::new();
    for root in requested_roots {
        insert_name(&mut roots, root);
    }
    if roots.is_empty() {
        roots = collect_defined_names(&objects);
    }
    if needs_start && !has_defined_symbol(&objects, b"_start") {
        insert_name(&mut roots, LIBRARY_START);
    }

    loop {
        let defined = collect_defined_names(&objects);
        let unresolved = collect_unresolved_names(&objects, &defined, &roots)?;
        let mut changed = false;
        for member in &mut archive_members {
            let Some(object) = member.object.as_ref() else {
                continue;
            };
            if object_defines_any(object, &unresolved) {
                objects.push(member.object.take().unwrap());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    if objects.is_empty() {
        return Err("ristux-ld: no linkable object inputs");
    }
    Ok((objects, roots.into_iter().collect()))
}

fn link_objects(inputs: Vec<Vec<u8>>, options: &LinkOptions<'_>) -> Result<Vec<u8>, &'static str> {
    let mut requested_roots = options.export_roots.clone();
    if options.mode == LinkMode::Executable {
        requested_roots.push(options.entry.to_vec());
        if options.entry == b"_start" {
            requested_roots.push(b"main".to_vec());
        }
    }
    let needs_start = options.mode == LinkMode::Executable && options.entry == b"_start";
    let (mut objects, roots) = select_link_objects(inputs, &requested_roots, needs_start)?;
    if needs_start && !has_defined_symbol(&objects, b"_start") {
        let has_library = has_defined_symbol(&objects, LIBRARY_START);
        if has_library || has_defined_symbol(&objects, b"main") {
            objects.push(parse_object(make_crt0_object(has_library))?);
        }
    }
    mark_live_sections(&mut objects, &roots)?;
    let frame_count = match is_wanted(&objects, FRAMES_HEADER)? {
        true => Some(keep_frames(&mut objects)?),
        false => None,
    };
    let base = if options.mode == LinkMode::Shared {
        DYN_BASE
    } else {
        BASE
    };
    let frames = layout_sections(&mut objects, base, frame_count);
    let mut globals = collect_globals(&objects)?;
    let (start, end) = segment_bounds(&objects, SegmentKind::Text).unwrap_or_default();
    globals.add(CODE_START, start, true)?;
    globals.add(CODE_END, end, true)?;
    if let Some(frames) = &frames {
        globals.add(FRAMES_HEADER, frames.header, true)?;
    }
    let entry = if options.mode == LinkMode::Shared {
        0
    } else {
        find_entry(&globals, options.entry)?
    };
    let mut segments = build_segments(&objects, frames.as_ref())?;
    let rustc_metadata = collect_rustc_metadata(&objects)?;
    report_undefined_symbols(&objects, &globals)?;
    let relocations = apply_relocations(&objects, &globals, &mut segments, options.mode, base)?;
    if segments.is_empty() {
        return Err("ristux-ld: no loadable sections");
    }
    if let Some(frames) = &frames {
        let rodata = segment_mut(&mut segments, SegmentKind::Rodata)
            .ok_or("ristux-ld: frames without a segment")?;
        write_frame_header(rodata, frames)?;
    }
    let exported_globals = if options.mode == LinkMode::Shared {
        globals
            .list
            .iter()
            .filter(|global| roots.iter().any(|root| root == &global.name))
            .map(|global| Global {
                name: global.name.clone(),
                value: global.value,
                weak: global.weak,
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut output = write_elf(
        &mut segments,
        entry,
        options.mode,
        &relocations,
        &exported_globals,
        &rustc_metadata,
        frames.as_ref(),
    );
    if options.mode == LinkMode::Executable && !options.strips_all {
        let debug = match options.strips_debug {
            true => Vec::new(),
            false => collect_debug_sections(&objects, &globals)?,
        };
        append_symbols(&mut output, &objects, &segments, &debug);
    }
    Ok(output)
}

fn is_strip_debug(arg: &[u8]) -> bool {
    matches!(
        arg,
        b"--strip-debug" | b"-S" | b"-Wl,--strip-debug" | b"-Wl,-S"
    )
}

/// Also as `rustc` passes it through a compiler for C.
fn is_strip_all(arg: &[u8]) -> bool {
    matches!(arg, b"--strip-all" | b"-s" | b"-Wl,--strip-all" | b"-Wl,-s")
}

/// Libraries that belong to the one for C on Linux. The functions of all of them are in `std`.
fn is_part_of_std(library: &[u8]) -> bool {
    matches!(
        library,
        b"c" | b"m" | b"dl" | b"pthread" | b"rt" | b"util" | b"gcc" | b"gcc_s" | b"gcc_eh"
    )
}

fn is_ignored_flag(arg: &[u8]) -> bool {
    matches!(
        arg,
        b"--as-needed"
            | b"--no-as-needed"
            | b"-Bstatic"
            | b"-Bdynamic"
            | b"--eh-frame-hdr"
            | b"--gc-sections"
            | b"--no-gc-sections"
            | b"-static"
            | b"--no-dynamic-linker"
    ) || arg.starts_with(b"-O")
        || arg.starts_with(b"-soname=")
}

fn parse_version_script_exports(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut exports = Vec::new();
    let Some(global_start) = bytes
        .windows(b"global:".len())
        .position(|window| window == b"global:")
        .map(|offset| offset + b"global:".len())
    else {
        return exports;
    };
    let tail = &bytes[global_start..];
    let end = tail
        .windows(b"local:".len())
        .position(|window| window == b"local:")
        .unwrap_or(tail.len());
    let globals = &tail[..end];
    let mut cursor = 0usize;
    while cursor < globals.len() {
        while cursor < globals.len()
            && !(globals[cursor].is_ascii_alphanumeric()
                || matches!(globals[cursor], b'_' | b'$' | b'.'))
        {
            cursor += 1;
        }
        let start = cursor;
        while cursor < globals.len()
            && (globals[cursor].is_ascii_alphanumeric()
                || matches!(globals[cursor], b'_' | b'$' | b'.'))
        {
            cursor += 1;
        }
        if cursor > start {
            exports.push(globals[start..cursor].to_vec());
        }
    }
    exports
}

fn is_ignored_wl_flag(arg: &[u8]) -> bool {
    if !arg.starts_with(b"-Wl,") {
        return false;
    }

    let mut parts = arg[4..].split(|byte| *byte == b',');
    while let Some(part) = parts.next() {
        match part {
            b"" | b"--as-needed" | b"--no-as-needed" | b"--gc-sections" | b"--no-gc-sections"
            | b"--eh-frame-hdr" => {}
            b"-z" | b"-rpath" | b"-rpath-link" | b"--dynamic-linker" => {
                let _ = parts.next();
            }
            _ if part.starts_with(b"-O") => {}
            _ => return false,
        }
    }
    true
}

fn is_ristux_crt0_flag(arg: &[u8]) -> bool {
    arg == b"--ristux-crt0"
}

fn option_value_name(arg: &[u8]) -> Option<&'static str> {
    if arg == b"-L" {
        Some("-L")
    } else if arg == b"-z" {
        Some("-z")
    } else if arg == b"-T" || arg == b"--script" {
        Some("-T")
    } else {
        None
    }
}

fn parse_args<'a>(
    args: &'a [&'a [u8]],
) -> Result<
    (
        Vec<&'a [u8]>,
        &'a [u8],
        &'a [u8],
        bool,
        bool,
        Option<&'a [u8]>,
    ),
    &'static str,
> {
    let mut output = b"a.out".as_slice();
    let mut entry = b"_start".as_slice();
    let mut include_crt0 = false;
    let mut shared = false;
    let mut version_script = None;
    let mut inputs = Vec::new();
    let mut index = 1usize;
    while index < args.len() {
        let arg = args[index];
        if arg == b"-o" {
            index += 1;
            output = *args
                .get(index)
                .ok_or("ristux-ld: missing output after -o")?;
        } else if arg == b"-e" || arg == b"--entry" {
            index += 1;
            entry = *args
                .get(index)
                .ok_or("ristux-ld: missing entry symbol after -e")?;
        } else if is_ristux_crt0_flag(arg) {
            include_crt0 = true;
        } else if arg == b"-shared" || arg == b"--shared" {
            shared = true;
        } else if arg == b"--version-script" {
            index += 1;
            version_script = Some(
                *args
                    .get(index)
                    .ok_or("ristux-ld: missing file after --version-script")?,
            );
        } else if let Some(path) = arg.strip_prefix(b"--version-script=") {
            version_script = Some(path);
        } else if arg == b"--no-undefined-version" {
            // The Ristux linker validates requested exports itself.
        } else if is_strip_all(arg)
            || is_strip_debug(arg)
            || is_ignored_flag(arg)
            || is_ignored_wl_flag(arg)
        {
            // rustc emits GNU linker mode flags even for our static-only
            // linker. They do not change the current Ristux output model.
        } else if let Some(option) = option_value_name(arg) {
            index += 1;
            args.get(index).ok_or(match option {
                "-L" => "ristux-ld: missing directory after -L",
                "-z" => "ristux-ld: missing keyword after -z",
                _ => "ristux-ld: missing linker script after -T",
            })?;
        } else if arg.starts_with(b"-L") || arg.starts_with(b"-z") || arg.starts_with(b"-T") {
            // Joined spellings such as -L/path, -znoexecstack, and -Tlinker.ld.
        } else if let Some(name) = arg.strip_prefix(b"-l") {
            if !is_part_of_std(name) {
                write_all(2, b"ristux-ld: there is no library called ");
                write_all(2, name);
                write_all(2, b"\n");
                return Err("ristux-ld: only libraries in Rust can be linked");
            }
        } else if arg.starts_with(b"-") {
            write_all(2, b"ristux-ld: ");
            write_all(2, arg);
            write_all(2, b"\n");
            return Err("ristux-ld: unsupported option");
        } else {
            inputs.push(arg);
        }
        index += 1;
    }
    if inputs.is_empty() {
        return Err("ristux-ld: no input objects");
    }
    Ok((inputs, output, entry, include_crt0, shared, version_script))
}

fn run_link(args: &[&[u8]]) -> i32 {
    let (input_paths, output_path, entry, include_crt0, shared, version_script) =
        match parse_args(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                print_err(err.as_bytes());
                return 2;
            }
        };
    let mut inputs = Vec::new();
    for path in input_paths {
        let Some(bytes) = read_file(path) else {
            print_err(b"ristux-ld: cannot read input");
            return 1;
        };
        inputs.push(bytes);
    }
    if include_crt0 {
        inputs.insert(0, make_crt0_object(false));
    }
    let export_roots = if let Some(path) = version_script {
        let Some(bytes) = read_file(path) else {
            print_err(b"ristux-ld: cannot read version script");
            return 1;
        };
        parse_version_script_exports(&bytes)
    } else {
        Vec::new()
    };
    let options = LinkOptions {
        mode: if shared {
            LinkMode::Shared
        } else {
            LinkMode::Executable
        },
        entry,
        export_roots,
        strips_all: args.iter().any(|arg| is_strip_all(arg)),
        strips_debug: args.iter().any(|arg| is_strip_debug(arg)),
    };
    let image = match link_objects(inputs, &options) {
        Ok(image) => image,
        Err(err) => {
            print_err(err.as_bytes());
            return 1;
        }
    };
    if !write_file(output_path, &image) {
        print_err(b"ristux-ld: cannot write output");
        return 1;
    }
    0
}

/// The first code of a program. The kernel puts the arguments, their number, and the
/// environment into the registers for the first three arguments of a function. The C library
/// also gets the address of `main`, and does not return. Without it, this calls `main`, and
/// ends the program with its result.
fn make_crt0_object(has_library: bool) -> Vec<u8> {
    // The places in the code with the distance to a symbol, and the number of the symbol.
    let (text, strtab, relocations): (&[u8], &[u8], &[(u64, u64)]) = if has_library {
        (
            // and rsp, -16; lea rcx, [rip + main]; call ristux_start; hlt
            b"\x48\x83\xe4\xf0\x48\x8d\x0d\x00\x00\x00\x00\xe8\x00\x00\x00\x00\xf4",
            b"\0_start\0main\0ristux_start\0",
            &[(7, 2), (12, 3)],
        )
    } else {
        (
            // and rsp, -16; call main; mov edi, eax; mov eax, 60; syscall; hlt
            b"\x48\x83\xe4\xf0\xe8\x00\x00\x00\x00\x89\xc7\xb8\x3c\x00\x00\x00\x0f\x05\xf4",
            b"\0_start\0main\0",
            &[(5, 2)],
        )
    };
    let shstr = b"\0.text\0.rela.text\0.symtab\0.strtab\0.shstrtab\0";
    let mut out = Vec::new();
    out.resize(64, 0);
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = EI_CLASS_64;
    out[5] = EI_DATA_LE;
    out[6] = 1;
    put_u16(&mut out, 16, ET_REL);
    put_u16(&mut out, 18, EM_X86_64);
    put_u32(&mut out, 20, 1);
    put_u16(&mut out, 52, 64);
    put_u16(&mut out, 58, 64);
    put_u16(&mut out, 60, 6);
    put_u16(&mut out, 62, 5);

    let text_off = out.len() as u64;
    out.extend_from_slice(text);
    while out.len() % 8 != 0 {
        out.push(0);
    }

    let rela_off = out.len() as u64;
    for (offset, symbol) in relocations {
        push_u64(&mut out, *offset);
        push_u64(&mut out, (symbol << 32) | R_X86_64_PLT32 as u64);
        push_u64(&mut out, (-4i64) as u64);
    }
    let rela_len = out.len() as u64 - rela_off;

    let symtab_off = out.len() as u64;
    out.resize(out.len() + 24, 0);
    let mut start_sym = Vec::new();
    push_u32(&mut start_sym, 1);
    start_sym.push(0x12);
    start_sym.push(0);
    push_u16(&mut start_sym, 1);
    push_u64(&mut start_sym, 0);
    push_u64(&mut start_sym, text.len() as u64);
    out.extend_from_slice(&start_sym);
    // The names of the others follow that of `_start`.
    let mut name = b"\0_start\0".len();
    while name < strtab.len() {
        push_u32(&mut out, name as u32);
        out.push(0x10);
        out.push(0);
        push_u16(&mut out, SHN_UNDEF as u16);
        push_u64(&mut out, 0);
        push_u64(&mut out, 0);
        while strtab[name] != 0 {
            name += 1;
        }
        name += 1;
    }
    let symtab_len = out.len() as u64 - symtab_off;

    let strtab_off = out.len() as u64;
    out.extend_from_slice(strtab);
    let shstr_off = out.len() as u64;
    out.extend_from_slice(shstr);
    while out.len() % 8 != 0 {
        out.push(0);
    }
    let shoff = out.len() as u64;
    out.resize(out.len() + 6 * 64, 0);
    put_u64(&mut out, 40, shoff);

    write_shdr(
        &mut out,
        shoff,
        1,
        1,
        SHT_PROGBITS,
        SHF_ALLOC | SHF_EXECINSTR,
        text_off,
        text.len() as u64,
        0,
        0,
        16,
        0,
    );
    write_shdr(
        &mut out, shoff, 2, 7, SHT_RELA, 0, rela_off, rela_len, 3, 1, 8, 24,
    );
    write_shdr(
        &mut out, shoff, 3, 18, SHT_SYMTAB, 0, symtab_off, symtab_len, 4, 1, 8, 24,
    );
    write_shdr(
        &mut out,
        shoff,
        4,
        26,
        SHT_STRTAB,
        0,
        strtab_off,
        strtab.len() as u64,
        0,
        0,
        1,
        0,
    );
    write_shdr(
        &mut out,
        shoff,
        5,
        34,
        SHT_STRTAB,
        0,
        shstr_off,
        shstr.len() as u64,
        0,
        0,
        1,
        0,
    );
    out
}

fn make_selftest_object() -> Vec<u8> {
    let text = b"\x48\xc7\xc0\x3c\x00\x00\x00\x48\x31\xff\x0f\x05";
    let strtab = b"\0_start\0";
    let shstr = b"\0.text\0.symtab\0.strtab\0.shstrtab\0";
    let mut out = Vec::new();
    out.resize(64, 0);
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = EI_CLASS_64;
    out[5] = EI_DATA_LE;
    out[6] = 1;
    put_u16(&mut out, 16, ET_REL);
    put_u16(&mut out, 18, EM_X86_64);
    put_u32(&mut out, 20, 1);
    put_u16(&mut out, 52, 64);
    put_u16(&mut out, 58, 64);
    put_u16(&mut out, 60, 5);
    put_u16(&mut out, 62, 4);

    let text_off = out.len() as u64;
    out.extend_from_slice(text);
    while out.len() % 8 != 0 {
        out.push(0);
    }
    let symtab_off = out.len() as u64;
    out.resize(out.len() + 24, 0);
    let mut sym = Vec::new();
    push_u32(&mut sym, 1);
    sym.push(0x12);
    sym.push(0);
    push_u16(&mut sym, 1);
    push_u64(&mut sym, 0);
    push_u64(&mut sym, text.len() as u64);
    out.extend_from_slice(&sym);
    let strtab_off = out.len() as u64;
    out.extend_from_slice(strtab);
    let shstr_off = out.len() as u64;
    out.extend_from_slice(shstr);
    while out.len() % 8 != 0 {
        out.push(0);
    }
    let shoff = out.len() as u64;
    out.resize(out.len() + 5 * 64, 0);
    put_u64(&mut out, 40, shoff);

    write_shdr(
        &mut out,
        shoff,
        1,
        1,
        SHT_PROGBITS,
        SHF_ALLOC | SHF_EXECINSTR,
        text_off,
        text.len() as u64,
        0,
        0,
        16,
        0,
    );
    write_shdr(
        &mut out, shoff, 2, 7, SHT_SYMTAB, 0, symtab_off, 48, 3, 1, 8, 24,
    );
    write_shdr(
        &mut out,
        shoff,
        3,
        15,
        SHT_STRTAB,
        0,
        strtab_off,
        strtab.len() as u64,
        0,
        0,
        1,
        0,
    );
    write_shdr(
        &mut out,
        shoff,
        4,
        23,
        SHT_STRTAB,
        0,
        shstr_off,
        shstr.len() as u64,
        0,
        0,
        1,
        0,
    );
    out
}

fn push_archive_member(out: &mut Vec<u8>, name: &[u8], data: &[u8]) {
    push_ar_field(out, name, 16);
    push_ar_decimal(out, 0, 12);
    push_ar_decimal(out, 0, 6);
    push_ar_decimal(out, 0, 6);
    push_ar_field(out, b"100644", 8);
    push_ar_decimal(out, data.len(), 10);
    out.extend_from_slice(b"`\n");
    out.extend_from_slice(data);
    if data.len() & 1 != 0 {
        out.push(b'\n');
    }
}

fn make_selftest_archive() -> Vec<u8> {
    let object = make_selftest_object();
    let mut out = Vec::new();
    out.extend_from_slice(AR_MAGIC);
    push_archive_member(&mut out, b"selftest.o/", &object);
    out
}

fn write_shdr(
    out: &mut [u8],
    shoff: u64,
    index: usize,
    name: u32,
    typ: u32,
    flags: u64,
    offset: u64,
    size: u64,
    link: u32,
    info: u32,
    addralign: u64,
    entsize: u64,
) {
    let off = shoff as usize + index * 64;
    put_u32(out, off, name);
    put_u32(out, off + 4, typ);
    put_u64(out, off + 8, flags);
    put_u64(out, off + 24, offset);
    put_u64(out, off + 32, size);
    put_u32(out, off + 40, link);
    put_u32(out, off + 44, info);
    put_u64(out, off + 48, addralign);
    put_u64(out, off + 56, entsize);
}

fn self_test() -> i32 {
    let object = make_selftest_object();
    let mut objects = Vec::new();
    objects.push(object);
    let options = LinkOptions {
        mode: LinkMode::Executable,
        entry: b"_start",
        export_roots: Vec::new(),
        strips_all: false,
        strips_debug: false,
    };
    let image = match link_objects(objects, &options) {
        Ok(image) => image,
        Err(err) => {
            print_err(err.as_bytes());
            return 1;
        }
    };
    if image.get(0..4) != Some(b"\x7fELF")
        || read_u16(&image, 16).ok() != Some(ET_EXEC)
        || read_u16(&image, 18).ok() != Some(EM_X86_64)
        || read_u64(&image, 24).unwrap_or(0) < BASE
    {
        print_err(b"ristux-ld: self-test output is not executable ELF");
        return 1;
    }
    let _ = write_all(1, b"ristux-ld: self-test linked static ELF64 ET_EXEC\n");
    0
}

fn archive_self_test() -> i32 {
    let archive = make_selftest_archive();
    let mut inputs = Vec::new();
    inputs.push(archive);
    let options = LinkOptions {
        mode: LinkMode::Executable,
        entry: b"_start",
        export_roots: Vec::new(),
        strips_all: false,
        strips_debug: false,
    };
    let image = match link_objects(inputs, &options) {
        Ok(image) => image,
        Err(err) => {
            print_err(err.as_bytes());
            return 1;
        }
    };
    if image.get(0..4) != Some(b"\x7fELF")
        || read_u16(&image, 16).ok() != Some(ET_EXEC)
        || read_u16(&image, 18).ok() != Some(EM_X86_64)
        || read_u64(&image, 24).unwrap_or(0) < BASE
    {
        print_err(b"ristux-ld: archive self-test output is not executable ELF");
        return 1;
    }
    let _ = write_all(1, b"ristux-ld: self-test linked archive/rlib input\n");
    0
}

fn shared_self_test() -> i32 {
    let mut export_roots = Vec::new();
    export_roots.push(b"_start".to_vec());
    let options = LinkOptions {
        mode: LinkMode::Shared,
        entry: b"",
        export_roots,
        strips_all: false,
        strips_debug: false,
    };
    let mut inputs = Vec::new();
    inputs.push(make_selftest_object());
    let image = match link_objects(inputs, &options) {
        Ok(image) => image,
        Err(err) => {
            print_err(err.as_bytes());
            return 1;
        }
    };
    let footer = image.len().saturating_sub(8);
    if image.get(0..4) != Some(b"\x7fELF")
        || read_u16(&image, 16).ok() != Some(ET_DYN)
        || read_u64(&image, 24).ok() != Some(0)
        || image.get(footer..) != Some(DYN_FOOTER_MAGIC)
    {
        print_err(b"ristux-ld: shared self-test output is not a Ristux shared ELF");
        return 1;
    }
    let _ = write_all(1, b"ristux-ld: self-test linked relocatable ELF64 ET_DYN\n");
    0
}

fn main_inner(args: &[&[u8]]) -> i32 {
    if args.iter().any(|arg| *arg == b"--version" || *arg == b"-v") {
        let _ = write_all(1, b"ristux-ld 0.3.0-bootstrap\n");
        return 0;
    }
    if args.iter().any(|arg| *arg == b"--help" || *arg == b"-h") {
        let _ = write_all(
            1,
            b"usage: ristux-ld [--ristux-crt0] [-o OUTPUT] [-e SYMBOL] INPUT.o...\n",
        );
        let _ = write_all(
            1,
            b"links ELF64 x86_64 objects and archives into Ristux ET_EXEC or relocatable ET_DYN images\n",
        );
        return 0;
    }
    if args.iter().any(|arg| *arg == b"--self-test") {
        return self_test();
    }
    if args.iter().any(|arg| *arg == b"--self-test-archive") {
        return archive_self_test();
    }
    if args.iter().any(|arg| *arg == b"--self-test-shared") {
        return shared_self_test();
    }
    run_link(args)
}

#[cfg(not(ristux_ld_host))]
ristux_userland::program_main!(main_inner);

#[cfg(ristux_ld_host)]
fn main() {
    use std::os::unix::ffi::OsStrExt;

    let args_storage: Vec<Vec<u8>> = std::env::args_os()
        .map(|arg| arg.as_os_str().as_bytes().to_vec())
        .collect();
    let args: Vec<&[u8]> = args_storage.iter().map(Vec::as_slice).collect();
    std::process::exit(main_inner(&args));
}
