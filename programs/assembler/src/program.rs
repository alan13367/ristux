//! What the lines of a program make: sections, symbols, and bytes whose place is not fixed yet.

use std::collections::HashMap;

use crate::{
    expression::{Symbols, Value},
    instruction::{Encoded, Gap, Way},
};

pub const WRITE: u64 = 1;
pub const ALLOC: u64 = 2;
pub const EXECUTE: u64 = 4;
pub const MERGE: u64 = 0x10;
pub const STRINGS: u64 = 0x20;
pub const GROUP: u64 = 0x200;
pub const TLS: u64 = 0x400;

pub const PROGBITS: u32 = 1;
pub const NOTE: u32 = 7;
pub const NOBITS: u32 = 8;

pub enum Fragment {
    Bytes(Encoded),
    /// The short form as long as it reaches the target.
    Jump {
        near: Encoded,
        far: Encoded,
        is_far: bool,
    },
    Align {
        to: u64,
        /// Nothing stands for instructions without an effect.
        fill: Option<u8>,
        /// Nothing happens when more bytes than this are needed.
        most: u64,
    },
    /// Up to a place in the section, or so many bytes.
    Fill {
        count: Value,
        is_place: bool,
        byte: u8,
    },
}

pub struct Section {
    pub name: String,
    pub kind: u32,
    pub flags: u64,
    pub entry_size: u64,
    pub group: Option<String>,
    pub align: u64,
    pub fragments: Vec<Fragment>,
    /// Where each fragment begins, and the end. Only known when everything has its place.
    pub starts: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub section: usize,
    pub fragment: usize,
    pub offset: u64,
}

#[derive(Default)]
pub struct Symbol {
    pub place: Option<Place>,
    pub value: Option<Value>,
    pub is_global: bool,
    pub is_weak: bool,
    pub visibility: u8,
    pub kind: u8,
    pub size: Option<Value>,
    /// Size and alignment of a variable that several files can have.
    pub common: Option<(u64, u64)>,
    /// Something refers to it.
    pub is_used: bool,
}

/// Where a value is in the end.
pub enum Location {
    Number(i128),
    /// In a section of this file.
    Here {
        section: usize,
        offset: i128,
    },
    /// Elsewhere, or in a symbol that others can replace.
    Symbol {
        symbol: usize,
        offset: i128,
    },
}

#[derive(Default)]
pub struct Program {
    pub sections: Vec<Section>,
    pub current: usize,
    pub previous: usize,
    pub stack: Vec<(usize, usize)>,
    pub names: Vec<String>,
    pub symbols: Vec<Symbol>,
    indexes: HashMap<String, usize>,
    near: HashMap<u32, usize>,
    hidden: usize,
}

impl Symbols for Program {
    fn set_value(&self, name: &str) -> Option<Value> {
        self.symbols[*self.indexes.get(name)?].value.clone()
    }

    fn here(&mut self) -> String {
        self.hidden += 1;
        let name = format!(".L here {}", self.hidden);
        let place = self.place();
        let index = self.symbol(&name);
        self.symbols[index].place = Some(place);
        name
    }

    fn near(&self, label: u32, is_ahead: bool) -> Result<String, String> {
        let count = self.near.get(&label).copied().unwrap_or(0) + usize::from(is_ahead);
        match count {
            0 => Err(format!("there is no label {label} before this")),
            _ => Ok(near_name(label, count)),
        }
    }
}

fn near_name(label: u32, count: usize) -> String {
    format!(".L near {label} {count}")
}

/// Labels that stay in this file and are not written to it.
pub fn is_private(name: &str) -> bool {
    name.starts_with(".L")
}

impl Program {
    pub fn new() -> Self {
        let mut program = Self::default();
        program.select(".text", None);
        program
    }

    pub fn symbol(&mut self, name: &str) -> usize {
        if let Some(index) = self.indexes.get(name) {
            return *index;
        }
        self.indexes.insert(name.into(), self.names.len());
        self.names.push(name.into());
        self.symbols.push(Symbol::default());
        self.names.len() - 1
    }

    pub fn index(&self, name: &str) -> Option<usize> {
        self.indexes.get(name).copied()
    }

    pub fn section(&mut self) -> &mut Section {
        &mut self.sections[self.current]
    }

    /// Goes on in a section. Some have usual properties, and others get those that are given.
    pub fn select(&mut self, name: &str, properties: Option<(u32, u64, u64, Option<String>)>) {
        let group = properties
            .as_ref()
            .and_then(|(_, _, _, group)| group.clone());
        let known = (self.sections.iter()).position(|section| {
            section.name == name && (section.group == group || properties.is_none())
        });
        let index = known.unwrap_or_else(|| {
            let (kind, flags, entry_size, group) = properties.unwrap_or_else(|| {
                let (kind, flags) = usual_properties(name);
                (kind, flags, 0, None)
            });
            self.sections.push(Section {
                name: name.into(),
                kind,
                flags,
                entry_size,
                group,
                align: 1,
                fragments: Vec::new(),
                starts: Vec::new(),
            });
            self.sections.len() - 1
        });
        self.previous = std::mem::replace(&mut self.current, index);
    }

    /// The current place, where the next byte goes.
    pub fn place(&mut self) -> Place {
        let section = self.current;
        let fragments = &mut self.sections[section].fragments;
        if !matches!(fragments.last(), Some(Fragment::Bytes(_))) {
            fragments.push(Fragment::Bytes(Encoded::default()));
        }
        let offset = match fragments.last() {
            Some(Fragment::Bytes(encoded)) => encoded.bytes.len() as u64,
            _ => 0,
        };
        Place {
            section,
            fragment: fragments.len() - 1,
            offset,
        }
    }

    fn bytes(&mut self) -> &mut Encoded {
        self.place();
        match self.section().fragments.last_mut() {
            Some(Fragment::Bytes(encoded)) => encoded,
            _ => unreachable!("place() makes one"),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.bytes().bytes.extend_from_slice(bytes);
    }

    pub fn push_encoded(&mut self, encoded: Encoded) {
        let current = self.bytes();
        let start = current.bytes.len();
        current.bytes.extend(encoded.bytes);
        current.gaps.extend(encoded.gaps.into_iter().map(|gap| Gap {
            at: gap.at + start,
            ..gap
        }));
    }

    /// A value in so many bytes, which can still be unknown.
    pub fn push_value(&mut self, value: Value, size: usize, way: Way) -> Result<(), String> {
        let mut bytes = vec![0; size];
        let gaps = match value.as_number() {
            Some(number) if way == Way::Plain => {
                write_number(&mut bytes, number, way)?;
                Vec::new()
            }
            _ => vec![Gap {
                at: 0,
                size,
                way,
                value,
            }],
        };
        self.push_encoded(Encoded { bytes, gaps });
        Ok(())
    }

    pub fn define(&mut self, name: &str) -> Result<(), String> {
        let place = self.place();
        let index = self.symbol(name);
        let symbol = &mut self.symbols[index];
        if symbol.place.is_some() || symbol.value.is_some() {
            return Err(format!("'{name}' exists already"));
        }
        symbol.place = Some(place);
        Ok(())
    }

    pub fn define_near(&mut self, label: u32) -> Result<(), String> {
        let count = self.near.entry(label).or_default();
        *count += 1;
        let name = near_name(label, *count);
        self.define(&name)
    }

    /// The distance between two labels when nothing between them can still grow.
    pub fn known(&self, value: &Value) -> Option<i128> {
        let place = |name: &str| self.symbols[*self.indexes.get(name)?].place;
        match (&value.plus, &value.minus) {
            (None, None) => Some(value.constant),
            (Some(plus), Some(minus)) if plus.modifier.is_none() => {
                let (plus, minus) = (place(&plus.name)?, place(minus)?);
                let is_near = (plus.section, plus.fragment) == (minus.section, minus.fragment);
                is_near.then(|| value.constant + i128::from(plus.offset) - i128::from(minus.offset))
            }
            _ => None,
        }
    }

    fn offset(&self, place: Place) -> u64 {
        self.sections[place.section].starts[place.fragment] + place.offset
    }

    /// Where a symbol is, through others that it stands for.
    fn locate_symbol(&self, index: usize, depth: usize) -> Result<Location, String> {
        let symbol = &self.symbols[index];
        if symbol.is_weak || symbol.common.is_some() {
            return Ok(Location::Symbol {
                symbol: index,
                offset: 0,
            });
        }
        if let Some(place) = symbol.place {
            return Ok(Location::Here {
                section: place.section,
                offset: self.offset(place).into(),
            });
        }
        match &symbol.value {
            Some(_) if depth > 20 => Err(format!("'{}' depends on itself", self.names[index])),
            Some(value) => self.locate_at(value, depth + 1),
            None => Ok(Location::Symbol {
                symbol: index,
                offset: 0,
            }),
        }
    }

    pub fn locate(&self, value: &Value) -> Result<Location, String> {
        self.locate_at(value, 0)
    }

    fn locate_at(&self, value: &Value, depth: usize) -> Result<Location, String> {
        let find = |name: &str| {
            let index = self
                .indexes
                .get(name)
                .ok_or_else(|| format!("'{name}' does not exist"))?;
            self.locate_symbol(*index, depth)
        };
        let plus = match &value.plus {
            Some(plus) => find(&plus.name)?,
            None => Location::Number(0),
        };
        let minus = match &value.minus {
            Some(minus) => find(minus)?,
            None => Location::Number(0),
        };
        let constant = value.constant;
        let error = || "the distance between these places is not known".to_owned();
        Ok(match (plus, minus) {
            (Location::Number(a), Location::Number(b)) => Location::Number(a - b + constant),
            (Location::Here { section, offset }, Location::Number(b)) => Location::Here {
                section,
                offset: offset - b + constant,
            },
            (Location::Symbol { symbol, offset }, Location::Number(b)) => Location::Symbol {
                symbol,
                offset: offset - b + constant,
            },
            (
                Location::Here { section, offset },
                Location::Here {
                    section: other,
                    offset: from,
                },
            ) if section == other => Location::Number(offset - from + constant),
            _ => return Err(error()),
        })
    }

    /// Notes all symbols that something refers to, so that those of other files exist.
    pub fn use_symbols(&mut self) {
        let mut used = Vec::new();
        let mut note = |value: &Value| {
            used.extend(value.plus.iter().map(|plus| plus.name.clone()));
            used.extend(value.minus.clone());
        };
        for fragment in self.sections.iter().flat_map(|section| &section.fragments) {
            match fragment {
                Fragment::Bytes(encoded) => encoded.gaps.iter().for_each(|gap| note(&gap.value)),
                Fragment::Jump { far, .. } => far.gaps.iter().for_each(|gap| note(&gap.value)),
                Fragment::Fill { count, .. } => note(count),
                Fragment::Align { .. } => {}
            }
        }
        for symbol in &self.symbols {
            symbol.value.iter().chain(&symbol.size).for_each(&mut note);
        }
        for name in used {
            let index = self.symbol(&name);
            self.symbols[index].is_used = true;
        }
    }

    /// Gives everything its place, and jumps the form that they need.
    pub fn arrange(&mut self) -> Result<(), String> {
        for section in &mut self.sections {
            section.starts = vec![0; section.fragments.len() + 1];
        }
        loop {
            let mut has_changed = false;
            for index in 0..self.sections.len() {
                let mut at = 0;
                let mut starts = Vec::with_capacity(self.sections[index].fragments.len() + 1);
                for fragment in &self.sections[index].fragments {
                    starts.push(at);
                    at += self.length(fragment, at)?;
                }
                starts.push(at);
                has_changed |= self.sections[index].starts != starts;
                self.sections[index].starts = starts;
            }
            let mut too_near = Vec::new();
            for (section, contents) in self.sections.iter().enumerate() {
                for (index, fragment) in contents.fragments.iter().enumerate() {
                    if let Fragment::Jump {
                        near,
                        is_far: false,
                        ..
                    } = fragment
                    {
                        let end = contents.starts[index] as i128 + near.bytes.len() as i128;
                        let target = &near.gaps[0].value;
                        let is_global = (target.plus.as_ref()).is_some_and(|plus| {
                            self.symbols[self.indexes[&plus.name]].is_global
                                || plus.modifier.is_some()
                        });
                        let reaches = match self.locate(target)? {
                            Location::Here {
                                section: to,
                                offset,
                            } => to == section && (-128..128).contains(&(offset - end)),
                            _ => false,
                        };
                        if !reaches || is_global {
                            too_near.push((section, index));
                        }
                    }
                }
            }
            for (section, index) in &too_near {
                if let Fragment::Jump { is_far, .. } =
                    &mut self.sections[*section].fragments[*index]
                {
                    *is_far = true;
                }
            }
            if !has_changed && too_near.is_empty() {
                return Ok(());
            }
        }
    }

    fn length(&self, fragment: &Fragment, at: u64) -> Result<u64, String> {
        Ok(match fragment {
            Fragment::Bytes(encoded) => encoded.bytes.len() as u64,
            Fragment::Jump { near, far, is_far } => {
                (if *is_far { far } else { near }).bytes.len() as u64
            }
            Fragment::Align { to, most, .. } => {
                let missing = at.next_multiple_of(*to) - at;
                if missing > *most { 0 } else { missing }
            }
            Fragment::Fill {
                count, is_place, ..
            } => {
                let count = match self.locate(count)? {
                    Location::Number(number) => number,
                    Location::Here { offset, .. } if *is_place => offset,
                    _ => return Err("the number of bytes is not known".into()),
                };
                let count = if *is_place {
                    count - i128::from(at)
                } else {
                    count
                };
                // On the first way through, the places are not right yet.
                let count = count.max(0);
                u64::try_from(count)
                    .ok()
                    .filter(|count| *count <= 1 << 30)
                    .ok_or("so many bytes are not possible")?
            }
        })
    }
}

fn usual_properties(name: &str) -> (u32, u64) {
    let is = |start: &str| name == start || name.starts_with(&format!("{start}."));
    if is(".text") || is(".init") || is(".fini") {
        (PROGBITS, ALLOC | EXECUTE)
    } else if is(".rodata") || is(".eh_frame") {
        (PROGBITS, ALLOC)
    } else if is(".bss") {
        (NOBITS, ALLOC | WRITE)
    } else if is(".tbss") {
        (NOBITS, ALLOC | WRITE | TLS)
    } else if is(".tdata") {
        (PROGBITS, ALLOC | WRITE | TLS)
    } else if is(".data") || is(".init_array") || is(".fini_array") {
        (PROGBITS, ALLOC | WRITE)
    } else if is(".note") && name != ".note.GNU-stack" {
        (NOTE, 0)
    } else {
        (PROGBITS, 0)
    }
}

pub fn write_number(bytes: &mut [u8], number: i128, way: Way) -> Result<(), String> {
    let limit = 1_i128 << (bytes.len() * 8).min(120);
    let highest = if way == Way::Plain { limit } else { limit / 2 };
    if !(-limit / 2..highest).contains(&number) {
        return Err(format!("{number} does not fit into {} bytes", bytes.len()));
    }
    let count = bytes.len();
    bytes.copy_from_slice(&number.to_le_bytes()[..count]);
    Ok(())
}
