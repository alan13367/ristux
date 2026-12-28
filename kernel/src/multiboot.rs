use core::{slice, str};

use crate::memory::paging::phys_to_virt;

const TAG_END: u32 = 0;
const TAG_CMDLINE: u32 = 1;
const TAG_BOOTLOADER_NAME: u32 = 2;
const TAG_MODULE: u32 = 3;
const TAG_MMAP: u32 = 6;
const TAG_FRAMEBUFFER: u32 = 8;
const TAG_EFI_SYSTEM_TABLE: u32 = 12;
const TAG_ACPI_OLD: u32 = 14;
const TAG_ACPI_NEW: u32 = 15;
const TAG_EFI_MMAP: u32 = 17;

const MEMORY_AVAILABLE: u32 = 1;

#[derive(Clone, Copy)]
pub struct BootInfo {
    addr: usize,
    total_size: u32,
}

impl BootInfo {
    /// # Safety
    ///
    /// The address has to be the one that the boot loader gave.
    pub unsafe fn load(addr: usize) -> Result<Self, &'static str> {
        if addr == 0 || addr & 0x7 != 0 {
            return Err("Multiboot2 info address is null or unaligned");
        }

        // SAFETY: the caller says so.
        let total_size = unsafe { *(addr as *const u32) };
        if total_size < 16 {
            return Err("Multiboot2 info block is too small");
        }

        Ok(Self { addr, total_size })
    }

    /// The same information read through the physical map, which stays valid
    /// while a user address space is active. Needs `memory::init`.
    pub fn through_physical_map(&self) -> Self {
        Self {
            addr: phys_to_virt(self.addr),
            total_size: self.total_size,
        }
    }

    pub fn total_size(&self) -> u32 {
        self.total_size
    }

    pub fn range(&self) -> (usize, usize) {
        (self.addr, self.addr + self.total_size as usize)
    }

    pub fn bootloader_name(&self) -> Option<&'static str> {
        self.find_string(TAG_BOOTLOADER_NAME)
    }

    pub fn command_line(&self) -> Option<&'static str> {
        self.find_string(TAG_CMDLINE)
    }

    pub fn memory_map(&self) -> Option<MemoryMapIter> {
        let bytes = self.find_tag(TAG_MMAP)?.bytes;
        let size = u32_at(bytes, 0)? as usize;
        // Without room for the fields, no entry counts.
        let entries = bytes.get(8..).filter(|_| size >= SMALLEST_ENTRY).unwrap_or(&[]);
        Some(MemoryMapIter(entries.chunks_exact(size.max(SMALLEST_ENTRY))))
    }

    /// The physical address of the table of a UEFI with 64 bits.
    pub fn efi_system_table(&self) -> Option<usize> {
        let tag = self.find_tag(TAG_EFI_SYSTEM_TABLE)?;
        u64_at(tag.bytes, 0).map(|address| address as usize)
    }

    /// The memory as UEFI sees it.
    pub fn efi_memory_map(&self) -> impl Iterator<Item = EfiRegion> {
        const FIRST: usize = 8;
        const SMALLEST: usize = 40;
        const RUNTIME: u64 = 1 << 63;
        let bytes = self.find_tag(TAG_EFI_MMAP).map_or(&[][..], |tag| tag.bytes);
        // The tag begins with the size of its entries.
        let size = u32_at(bytes, 0).map_or(0, |size| size as usize);
        let entries = bytes.get(FIRST..).filter(|_| size >= SMALLEST).unwrap_or(&[]);
        entries.chunks_exact(size.max(SMALLEST)).map(|entry| {
            let read = |offset: usize| u64_at(entry, offset).unwrap_or(0);
            EfiRegion {
                start: read(8),
                bytes: read(24).saturating_mul(4096),
                is_runtime: read(32) & RUNTIME != 0,
                is_device: matches!(read(0) as u32, 11 | 12),
            }
        })
    }

    pub fn modules(&self) -> ModuleIter {
        ModuleIter { tags: self.tags() }
    }

    pub fn framebuffer(&self) -> Option<FramebufferInfo> {
        let bytes = self.find_tag(TAG_FRAMEBUFFER)?.bytes;
        // How colors are stored is not always there.
        let number = |offset: usize| bytes.get(offset).copied().unwrap_or(0);
        Some(FramebufferInfo {
            addr: u64_at(bytes, 0)?,
            pitch: u32_at(bytes, 8)?,
            width: u32_at(bytes, 12)?,
            height: u32_at(bytes, 16)?,
            bpp: *bytes.get(20)?,
            buffer_type: *bytes.get(21)?,
            red_field_position: number(24),
            red_mask_size: number(25),
            green_field_position: number(26),
            green_mask_size: number(27),
            blue_field_position: number(28),
            blue_mask_size: number(29),
        })
    }

    pub fn acpi_rsdp(&self) -> Option<AcpiRsdp> {
        self.find_tag(TAG_ACPI_NEW)
            .or_else(|| self.find_tag(TAG_ACPI_OLD))
            .filter(|tag| !tag.bytes.is_empty())
            .map(|tag| AcpiRsdp {
                addr: tag.bytes.as_ptr() as usize,
                length: tag.bytes.len(),
                revision: tag.bytes.get(15).copied().unwrap_or(0),
            })
    }

    pub fn print_summary(&self) {
        let (start, end) = self.range();
        crate::println!("Multiboot2 info size: {} bytes", self.total_size());
        crate::println!("Multiboot2 info range: {:#x}..{:#x}", start, end);

        match self.bootloader_name() {
            Some(name) => crate::println!("Bootloader: {}", name),
            None => crate::println!("Bootloader: <not provided>"),
        }

        match self.command_line() {
            Some(cmdline) => crate::println!("Kernel command line: {}", cmdline),
            None => crate::println!("Kernel command line: <not provided>"),
        }

        match self.framebuffer() {
            Some(framebuffer) => crate::println!(
                "Framebuffer: {:#x}, {}x{}x{}, pitch {}, type {}",
                framebuffer.addr,
                framebuffer.width,
                framebuffer.height,
                framebuffer.bpp,
                framebuffer.pitch,
                framebuffer.buffer_type
            ),
            None => crate::println!("Framebuffer: <not provided>"),
        }

        match self.acpi_rsdp() {
            Some(rsdp) => crate::println!(
                "ACPI RSDP: {:#x}, {} bytes, revision {}",
                rsdp.addr,
                rsdp.length,
                rsdp.revision
            ),
            None => crate::println!("ACPI RSDP: <not provided>"),
        }

        let mut module_count = 0usize;
        for module in self.modules() {
            module_count += 1;
            crate::println!(
                "Module {}: {:#x}..{:#x} {}",
                module_count,
                module.start,
                module.end,
                module.command_line
            );
            if module.command_line.contains("initrd") {
                crate::println!("Initrd module detected.");
            }
        }

        if module_count == 0 {
            crate::println!("No Multiboot2 modules detected.");
        }

        match self.memory_map() {
            Some(entries) => {
                crate::println!("Memory map:");
                for entry in entries {
                    crate::println!(
                        "  {:#018x}..{:#018x} {}",
                        entry.base_addr,
                        entry.base_addr + entry.length,
                        entry.kind_name()
                    );
                }
            }
            None => crate::println!("Memory map: <not provided>"),
        }
    }

    fn tags(&self) -> TagIter {
        // SAFETY: the boot loader has put so many bytes there, and nobody changes them.
        let bytes = unsafe { slice::from_raw_parts(self.addr as *const u8, self.total_size as usize) };
        TagIter { bytes, at: 8 }
    }

    fn find_tag(&self, typ: u32) -> Option<Tag> {
        self.tags().find(|tag| tag.typ == typ)
    }

    fn find_string(&self, typ: u32) -> Option<&'static str> {
        read_c_string(self.find_tag(typ)?.bytes)
    }
}

#[derive(Clone, Copy)]
struct Tag {
    typ: u32,
    /// What comes after the type and the size.
    bytes: &'static [u8],
}

struct TagIter {
    /// Everything that the boot loader says.
    bytes: &'static [u8],
    at: usize,
}

impl Iterator for TagIter {
    type Item = Tag;

    fn next(&mut self) -> Option<Self::Item> {
        let typ = u32_at(self.bytes, self.at)?;
        let size = u32_at(self.bytes, self.at + 4)? as usize;
        // One that is wrong ends the list, too, because nobody knows where the next one is.
        let bytes = self.bytes.get(self.at + 8..self.at.checked_add(size)?);
        let bytes = bytes.filter(|_| typ != TAG_END);
        self.at = match bytes {
            Some(_) => align_up(self.at + size, 8),
            None => self.bytes.len(),
        };
        Some(Tag { typ, bytes: bytes? })
    }
}

/// The fields of an entry take so much.
const SMALLEST_ENTRY: usize = 24;

pub struct MemoryMapIter(slice::ChunksExact<'static, u8>);

impl Iterator for MemoryMapIter {
    type Item = MemoryMapEntry;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = self.0.next()?;
        Some(MemoryMapEntry {
            base_addr: u64_at(entry, 0)?,
            length: u64_at(entry, 8)?,
            typ: u32_at(entry, 16)?,
        })
    }
}

pub struct EfiRegion {
    pub start: u64,
    pub bytes: u64,
    /// Whether the firmware needs it while a system runs.
    pub is_runtime: bool,
    /// Whether these are registers, and not memory.
    pub is_device: bool,
}

#[derive(Clone, Copy)]
pub struct MemoryMapEntry {
    pub base_addr: u64,
    pub length: u64,
    pub typ: u32,
}

impl MemoryMapEntry {
    pub fn is_available(&self) -> bool {
        self.typ == MEMORY_AVAILABLE
    }

    pub fn kind_name(&self) -> &'static str {
        if self.is_available() {
            return "available";
        }

        match self.typ {
            2 => "reserved",
            3 => "acpi reclaimable",
            4 => "nvs",
            5 => "badram",
            _ => "unknown",
        }
    }
}

impl Module {
    pub fn size(&self) -> usize {
        self.end.saturating_sub(self.start) as usize
    }

    pub fn bytes(&self) -> &'static [u8] {
        // SAFETY: the boot loader has put the module there, and the memory stays reserved.
        unsafe {
            slice::from_raw_parts(phys_to_virt(self.start as usize) as *const u8, self.size())
        }
    }
}

pub struct ModuleIter {
    tags: TagIter,
}

impl Iterator for ModuleIter {
    type Item = Module;

    fn next(&mut self) -> Option<Self::Item> {
        for tag in self.tags.by_ref() {
            if tag.typ != TAG_MODULE {
                continue;
            }
            let (Some(start), Some(end)) = (u32_at(tag.bytes, 0), u32_at(tag.bytes, 4)) else {
                continue;
            };
            let command_line = read_c_string(&tag.bytes[8..]).unwrap_or("");
            return Some(Module {
                start,
                end,
                command_line,
            });
        }

        None
    }
}

#[derive(Clone, Copy)]
pub struct Module {
    pub start: u32,
    pub end: u32,
    pub command_line: &'static str,
}

#[derive(Clone, Copy)]
pub struct FramebufferInfo {
    pub addr: u64,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    pub bpp: u8,
    pub buffer_type: u8,
    pub red_field_position: u8,
    pub red_mask_size: u8,
    pub green_field_position: u8,
    pub green_mask_size: u8,
    pub blue_field_position: u8,
    pub blue_mask_size: u8,
}

#[derive(Clone, Copy)]
pub struct AcpiRsdp {
    pub addr: usize,
    pub length: usize,
    pub revision: u8,
}

fn read_c_string(bytes: &'static [u8]) -> Option<&'static str> {
    let len = bytes.iter().position(|byte| *byte == 0)?;
    str::from_utf8(&bytes[..len]).ok()
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let bytes = bytes.get(offset..)?.first_chunk()?;
    Some(u32::from_le_bytes(*bytes))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let bytes = bytes.get(offset..)?.first_chunk()?;
    Some(u64::from_le_bytes(*bytes))
}

const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}
