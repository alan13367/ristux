//! The names of the functions in a program.

use std::{fs, io, path::Path};

const SYMTAB: u32 = 2;
const FUNCTION: u8 = 2;
const HEADER: usize = 64;
const SYMBOL: usize = 24;

struct Symbol {
    start: u64,
    size: u64,
    name: String,
}

#[derive(Default)]
pub struct Symbols(Vec<Symbol>);

impl Symbols {
    pub fn read(file: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::parse(&fs::read(file)?).unwrap_or_default())
    }

    fn parse(elf: &[u8]) -> Option<Self> {
        if !elf.starts_with(b"\x7fELF\x02\x01") {
            return None;
        }
        let headers = number(elf, 40, 8)? as usize;
        let count = number(elf, 60, 2)? as usize;
        let header = |index: usize| {
            let at = index.checked_mul(HEADER)?.checked_add(headers)?;
            elf.get(at..at.checked_add(HEADER)?)
        };
        let contents = |header: &[u8]| {
            let start = number(header, 24, 8)? as usize;
            elf.get(start..start.checked_add(number(header, 32, 8)? as usize)?)
        };
        let table = (0..count)
            .filter_map(header)
            .find(|header| number(header, 4, 4) == Some(SYMTAB.into()))?;
        let names = contents(header(number(table, 40, 4)? as usize)?)?;
        let mut symbols: Vec<_> = contents(table)?
            .chunks_exact(SYMBOL)
            .filter(|symbol| symbol[4] & 0xf == FUNCTION)
            .filter_map(|symbol| {
                let name = names.get(number(symbol, 0, 4)? as usize..)?;
                let end = name.iter().position(|byte| *byte == 0)?;
                let name = String::from_utf8_lossy(&name[..end]);
                Some(Symbol {
                    start: number(symbol, 8, 8)?,
                    size: number(symbol, 16, 8)?,
                    name: format!("{:#}", rustc_demangle::demangle(&name)),
                })
            })
            .collect();
        symbols.sort_by_key(|symbol| symbol.start);
        Some(Self(symbols))
    }

    /// The function at an address, and how far that is from its start.
    pub fn find(&self, addr: u64) -> Option<(&str, u64)> {
        let after = self.0.partition_point(|symbol| symbol.start <= addr);
        let symbol = self.0.get(after.checked_sub(1)?)?;
        let distance = addr - symbol.start;
        (symbol.size == 0 || distance < symbol.size).then_some((&symbol.name, distance))
    }
}

fn number(data: &[u8], at: usize, len: usize) -> Option<u64> {
    let bytes = data.get(at..at.checked_add(len)?)?;
    Some(
        bytes
            .iter()
            .rev()
            .fold(0, |sum, byte| sum << 8 | u64::from(*byte)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds() {
        let symbol = |start, size, name: &str| Symbol {
            start,
            size,
            name: name.into(),
        };
        let symbols = Symbols(vec![symbol(16, 8, "a"), symbol(32, 0, "b")]);
        assert_eq!(symbols.find(15), None);
        assert_eq!(symbols.find(20), Some(("a", 4)));
        assert_eq!(symbols.find(24), None);
        assert_eq!(symbols.find(40), Some(("b", 8)));
        assert!(Symbols::parse(b"\x7fELF\x02\x01").is_none());
    }
}
