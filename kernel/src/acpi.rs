//! Finds ACPI tables. Tables are read through the physical map.

use core::slice;

use crate::{memory::paging::phys_to_virt, multiboot::AcpiRsdp, sync::spinlock::SpinLock};

const HEADER_SIZE: usize = 36;
/// Larger lengths are treated as corruption.
const MAX_TABLE_SIZE: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
struct RootTable {
    address: usize,
    /// 8 bytes per entry in an XSDT, 4 in the older RSDT.
    entry_size: usize,
}

static ROOT: SpinLock<Option<RootTable>> = SpinLock::new(None);

pub fn init(rsdp: Option<AcpiRsdp>) {
    let root = rsdp.and_then(find_root);
    *ROOT.lock() = root;
    if root.is_none() {
        crate::println!("ACPI tables not found.");
    }
}

fn find_root(rsdp: AcpiRsdp) -> Option<RootTable> {
    // SAFETY: the boot loader has copied it there, and says how long it is.
    let bytes = unsafe { slice::from_raw_parts(rsdp.addr as *const u8, rsdp.length) };
    if bytes.len() < 20 || &bytes[..8] != b"RSD PTR " || !checksum_ok(&bytes[..20]) {
        return None;
    }
    if rsdp.revision >= 2 && bytes.len() >= HEADER_SIZE {
        let address = read_u64(bytes, 24)? as usize;
        if address != 0 && load(address, b"XSDT").is_some() {
            return Some(RootTable {
                address,
                entry_size: 8,
            });
        }
    }
    let address = read_u32(bytes, 16)? as usize;
    load(address, b"RSDT").map(|_| RootTable {
        address,
        entry_size: 4,
    })
}

/// Returns the first table with this signature, header included.
pub fn table(signature: &'static [u8; 4]) -> Option<&'static [u8]> {
    tables(signature).next()
}

fn tables(signature: &'static [u8; 4]) -> impl Iterator<Item = &'static [u8]> {
    let root = *ROOT.lock();
    let entry_size = root.map_or(8, |root| root.entry_size);
    let kind = if entry_size == 8 { b"XSDT" } else { b"RSDT" };
    root.and_then(|root| load(root.address, kind))
        .map_or(&[][..], |table| &table[HEADER_SIZE..])
        .chunks_exact(entry_size)
        .filter_map(move |entry| {
            let address = if entry_size == 8 {
                read_u64(entry, 0)? as usize
            } else {
                read_u32(entry, 0)? as usize
            };
            load(address, signature)
        })
}

/// The bytecode of the DSDT and all SSDTs, without their headers.
pub fn definition_blocks() -> impl Iterator<Item = &'static [u8]> {
    // The DSDT is not in the root table. The power table points to it, in newer
    // versions with 64 bits.
    let main = table(b"FACP").and_then(|fadt| {
        let newer = read_u64(fadt, 140).and_then(|address| load(address as usize, b"DSDT"));
        newer.or_else(|| load(read_u32(fadt, 40)? as usize, b"DSDT"))
    });
    main.into_iter()
        .chain(tables(b"SSDT"))
        .map(|table| &table[HEADER_SIZE..])
}

fn load(address: usize, signature: &[u8; 4]) -> Option<&'static [u8]> {
    // Firmware keeps its tables below 4 GiB, which is always mapped.
    if address == 0 || address + HEADER_SIZE > 0x1_0000_0000 {
        return None;
    }
    let start = phys_to_virt(address) as *const u8;
    // SAFETY: this memory is mapped, and the kernel writes nothing to it.
    let header = unsafe { slice::from_raw_parts(start, HEADER_SIZE) };
    let length = read_u32(header, 4)? as usize;
    if &header[..4] != signature
        || !(HEADER_SIZE..=MAX_TABLE_SIZE).contains(&length)
        || address + length > 0x1_0000_0000
    {
        return None;
    }
    // SAFETY: as above.
    let table = unsafe { slice::from_raw_parts(start, length) };
    checksum_ok(table).then_some(table)
}

fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) == 0
}

pub fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

pub fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

pub fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// The interrupt controller entries of the MADT as `(type, entry)`.
pub fn madt_entries() -> impl Iterator<Item = (u8, &'static [u8])> {
    let mut rest = table(b"APIC")
        .and_then(|madt| madt.get(44..))
        .unwrap_or(&[]);
    core::iter::from_fn(move || {
        let length = usize::from(*rest.get(1)?);
        if length < 2 || length > rest.len() {
            return None;
        }
        let (entry, next) = rest.split_at(length);
        rest = next;
        Some((entry[0], entry))
    })
}
