//! The boot menu of UEFI: which systems the firmware can start, and in what order.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

const PLACE: &str = "/sys/firmware/efi/efivars";
/// Who defines these variables: UEFI itself.
const VENDOR: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// Kept without power, and there for the firmware as well as for a running system.
const ATTRIBUTES: [u8; 4] = [7, 0, 0, 0];
const IS_ACTIVE: u32 = 1;

/// Whether this computer has such a menu.
pub fn is_uefi() -> bool {
    Path::new("/sys/firmware/efi").exists()
}

/// Something that the firmware can start.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Entry {
    pub number: u16,
    attributes: u32,
    pub name: String,
    /// Where it is, as a chain of nodes in the format of UEFI.
    path: Vec<u8>,
    /// What the program gets.
    data: Vec<u8>,
}

/// A partition, as it is in the path of an entry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Partition {
    pub number: u32,
    pub start: u64,
    pub sectors: u64,
    /// In the order of the bytes on the disk.
    pub id: [u8; 16],
}

const DISK_PARTITION: [u8; 2] = [4, 1];
const VENDOR_HARDWARE: [u8; 2] = [1, 4];
const FILE: [u8; 2] = [4, 4];
const END: [u8; 4] = [0x7f, 0xff, 4, 0];

impl Entry {
    /// An entry for a file on a partition, such as `\EFI\BOOT\BOOTX64.EFI`.
    pub fn new(name: &str, partition: &Partition, file: &str) -> Self {
        let mut path = Vec::new();
        let mut add = |kind: [u8; 2], data: &[u8]| {
            path.extend(kind);
            path.extend((data.len() as u16 + 4).to_le_bytes());
            path.extend(data);
        };
        let mut place = Vec::new();
        place.extend(partition.number.to_le_bytes());
        place.extend(partition.start.to_le_bytes());
        place.extend(partition.sectors.to_le_bytes());
        place.extend(partition.id);
        // The disk has a GPT, and the partition a GUID.
        place.extend([2, 2]);
        add(DISK_PARTITION, &place);
        add(FILE, &wide(file));
        path.extend(END);
        Self {
            number: 0,
            attributes: IS_ACTIVE,
            name: name.to_owned(),
            path,
            data: Vec::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        self.attributes & IS_ACTIVE != 0
    }

    pub fn set_active(&mut self, is_active: bool) {
        self.attributes = self.attributes & !IS_ACTIVE | u32::from(is_active);
    }

    fn parse(number: u16, bytes: &[u8]) -> Option<Self> {
        let (attributes, rest) = bytes.split_first_chunk()?;
        let (path_bytes, rest) = rest.split_first_chunk()?;
        let units = rest
            .chunks_exact(2)
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
        let name: Vec<u16> = units.take_while(|unit| *unit != 0).collect();
        let rest = rest.get((name.len() + 1) * 2..)?;
        let (path, data) = rest.split_at_checked(u16::from_le_bytes(*path_bytes).into())?;
        Some(Self {
            number,
            attributes: u32::from_le_bytes(*attributes),
            name: String::from_utf16_lossy(&name),
            path: path.to_vec(),
            data: data.to_vec(),
        })
    }

    fn bytes(&self) -> Vec<u8> {
        let mut bytes = self.attributes.to_le_bytes().to_vec();
        bytes.extend((self.path.len() as u16).to_le_bytes());
        bytes.extend(wide(&self.name));
        bytes.extend(&self.path);
        bytes.extend(&self.data);
        bytes
    }

    /// The kinds and contents of the nodes of the path.
    fn nodes(&self) -> impl Iterator<Item = ([u8; 2], &[u8])> {
        let mut rest = &self.path[..];
        std::iter::from_fn(move || {
            let ([kind, of, low, high], _) = rest.split_first_chunk()?;
            let length = usize::from(u16::from_le_bytes([*low, *high]));
            let node = rest.get(4..length)?;
            rest = &rest[length..];
            (*kind != END[0]).then_some(([*kind, *of], node))
        })
    }

    pub fn partition(&self) -> Option<Partition> {
        let (_, node) = self.nodes().find(|(kind, _)| *kind == DISK_PARTITION)?;
        let long = |at: usize| Some(u64::from_le_bytes(*node.get(at..)?.first_chunk()?));
        (node.get(37) == Some(&2)).then_some(())?;
        Some(Partition {
            number: long(0)? as u32,
            start: long(4)?,
            sectors: long(12)?,
            id: *node.get(20..)?.first_chunk()?,
        })
    }

    /// Where it is, as `efibootmgr` writes it.
    pub fn place(&self) -> String {
        let hex =
            |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
        let nodes = self.nodes().map(|(kind, node)| match kind {
            DISK_PARTITION => match self.partition() {
                Some(it) => format!(
                    "HD({},GPT,{},{:#x},{:#x})",
                    it.number,
                    guid(&it.id),
                    it.start,
                    it.sectors
                ),
                None => format!("HD({})", hex(node)),
            },
            FILE => {
                let units = node
                    .chunks_exact(2)
                    .map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
                let units: Vec<u16> = units.take_while(|unit| *unit != 0).collect();
                format!("File({})", String::from_utf16_lossy(&units))
            }
            VENDOR_HARDWARE if node.len() == 16 => {
                format!("VenHw({})", guid(node.first_chunk().unwrap_or(&[0; 16])))
            }
            _ => format!("Path({},{},{})", kind[0], kind[1], hex(node)),
        });
        nodes.collect::<Vec<_>>().join("/") + &hex(&self.data)
    }
}

/// UTF-16 with a zero at the end.
fn wide(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// The first three fields of a GUID have the lowest byte first.
const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];

pub fn guid(id: &[u8; 16]) -> String {
    let text = ORDER
        .iter()
        .map(|index| format!("{:02x}", id[*index]))
        .collect::<String>();
    [
        &text[..8],
        &text[8..12],
        &text[12..16],
        &text[16..20],
        &text[20..],
    ]
    .join("-")
}

pub fn parse_guid(text: &str) -> Option<[u8; 16]> {
    let digits: String = text.split('-').collect();
    let is_right = text.len() == 36 && digits.len() == 32 && digits.is_ascii();
    let mut id = [0; 16];
    for (place, index) in ORDER.iter().enumerate() {
        let digits = is_right.then(|| &digits[place * 2..place * 2 + 2])?;
        id[*index] = u8::from_str_radix(digits, 16).ok()?;
    }
    Some(id)
}

/// The menu as it is in the firmware. Changes are saved at once.
pub struct Menu {
    place: PathBuf,
}

impl Menu {
    pub fn open() -> io::Result<Self> {
        if !is_uefi() {
            return Err(io::Error::from(io::ErrorKind::Unsupported));
        }
        // Nobody else needs it, so it is not mounted when the computer starts.
        if fs::read_dir(PLACE)?.next().is_none() {
            let mount = Command::new("mount")
                .args(["-t", "efivarfs", "efivarfs", PLACE])
                .output()?;
            if !mount.status.success() {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
        }
        Ok(Self {
            place: PLACE.into(),
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.place.join(format!("{name}-{VENDOR}"))
    }

    fn read(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.path(name)) {
            Ok(bytes) => Ok(bytes.get(ATTRIBUTES.len()..).map(<[u8]>::to_vec)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn write(&self, name: &str, data: &[u8]) -> io::Result<()> {
        fs::write(self.path(name), [&ATTRIBUTES, data].concat())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.path(name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn numbers(&self, name: &str) -> io::Result<Vec<u16>> {
        let bytes = self.read(name)?.unwrap_or_default();
        let numbers = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
        Ok(numbers.collect())
    }

    /// All entries, also those that are not in the order.
    pub fn entries(&self) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for file in fs::read_dir(&self.place)? {
            let name = file?.file_name().to_string_lossy().into_owned();
            let number = name
                .strip_prefix("Boot")
                .and_then(|rest| rest.split_once('-'));
            let Some((digits, VENDOR)) = number else {
                continue;
            };
            let Some(number) = parse_number(digits).filter(|_| digits.len() == 4) else {
                continue;
            };
            let bytes = self.read(&format!("Boot{digits}"))?.unwrap_or_default();
            entries.extend(Entry::parse(number, &bytes));
        }
        entries.sort_by_key(|entry| entry.number);
        Ok(entries)
    }

    /// Which entry this system was started from.
    pub fn current(&self) -> io::Result<Option<u16>> {
        Ok(self.numbers("BootCurrent")?.first().copied())
    }

    /// Which entry is used only for the next start.
    pub fn next(&self) -> io::Result<Option<u16>> {
        Ok(self.numbers("BootNext")?.first().copied())
    }

    pub fn set_next(&self, number: Option<u16>) -> io::Result<()> {
        match number {
            Some(number) => self.write("BootNext", &number.to_le_bytes()),
            None => self.remove("BootNext"),
        }
    }

    /// How many seconds the firmware waits for a key.
    pub fn timeout(&self) -> io::Result<Option<u16>> {
        Ok(self.numbers("Timeout")?.first().copied())
    }

    pub fn order(&self) -> io::Result<Vec<u16>> {
        self.numbers("BootOrder")
    }

    pub fn set_order(&self, order: &[u16]) -> io::Result<()> {
        if order.is_empty() {
            return self.remove("BootOrder");
        }
        let bytes: Vec<u8> = order
            .iter()
            .flat_map(|number| number.to_le_bytes())
            .collect();
        self.write("BootOrder", &bytes)
    }

    /// Saves an entry under its number.
    pub fn save(&self, entry: &Entry) -> io::Result<()> {
        self.write(&format!("Boot{:04X}", entry.number), &entry.bytes())
    }

    /// Adds an entry under a free number, but not to the order.
    pub fn add(&self, mut entry: Entry) -> io::Result<u16> {
        // An entry that cannot be understood still has its number.
        let is_free = |number: &u16| !self.path(&format!("Boot{number:04X}")).exists();
        let number = (0..=u16::MAX).find(is_free);
        entry.number = number.ok_or(io::ErrorKind::StorageFull)?;
        self.save(&entry)?;
        Ok(entry.number)
    }

    /// Removes an entry, also from the order.
    pub fn delete(&self, number: u16) -> io::Result<()> {
        self.remove(&format!("Boot{number:04X}"))?;
        let mut order = self.order()?;
        if order.contains(&number) {
            order.retain(|other| *other != number);
            self.set_order(&order)?;
        }
        Ok(())
    }
}

/// The number of an entry, in hexadecimal digits.
pub fn parse_number(text: &str) -> Option<u16> {
    let is_right = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_right.then(|| u16::from_str_radix(text, 16).ok())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry() -> (Entry, Partition) {
        let partition = Partition {
            number: 2,
            start: 0x1000,
            sectors: 0x14000,
            id: parse_guid("c12a7328-f81f-11d2-ba4b-00a0c93ec93b").unwrap(),
        };
        let entry = Entry::new("Ristux", &partition, r"\EFI\BOOT\BOOTX64.EFI");
        (entry, partition)
    }

    #[test]
    fn entries_stay_the_same() {
        let (entry, partition) = entry();
        assert_eq!(Entry::parse(0, &entry.bytes()), Some(entry.clone()));
        assert_eq!(entry.partition(), Some(partition));
        assert_eq!(
            entry.place(),
            r"HD(2,GPT,c12a7328-f81f-11d2-ba4b-00a0c93ec93b,0x1000,0x14000)/File(\EFI\BOOT\BOOTX64.EFI)"
        );
    }

    #[test]
    fn damaged_entries() {
        let bytes = entry().0.bytes();
        for length in 0..bytes.len() {
            if let Some(entry) = Entry::parse(0, &bytes[..length]) {
                entry.place();
            }
        }
        let mut wrong = entry().0;
        wrong.path[2] = 0;
        assert_eq!((wrong.partition(), wrong.place()), (None, String::new()));
    }

    #[test]
    fn menus() {
        let place = std::env::temp_dir().join(format!("ristux-menu-{}", std::process::id()));
        fs::create_dir_all(&place).unwrap();
        let menu = Menu {
            place: place.clone(),
        };
        assert_eq!(menu.add(entry().0).unwrap(), 0);
        assert_eq!(menu.add(entry().0).unwrap(), 1);
        menu.set_order(&[1, 0]).unwrap();
        menu.delete(1).unwrap();
        assert_eq!(menu.order().unwrap(), [0]);
        assert_eq!(menu.entries().unwrap().len(), 1);
        fs::remove_dir_all(place).unwrap();
    }
}
