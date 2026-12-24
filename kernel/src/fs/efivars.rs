//! The variables of UEFI as files, as in the `efivarfs` of Linux. A name is that of the variable
//! and the GUID of who has made it. A file begins with four bytes for the attributes.
//!
//! Everything is read when the file system is mounted. Only the entries of the boot menu can be
//! changed: some firmware does not start any more when others of its variables are gone.

use alloc::{format, string::String, vec::Vec};
use core::ops::{Deref, DerefMut};

use super::{
    memfs::MemFs,
    node::{FsResult, Ino, NAME_MAX, NewContent, NewNode, VfsError},
};
use crate::{
    firmware::{self, FirmwareError, VariableName, Vendor},
    security::{FileMetadata, ROOT_GID, ROOT_UID},
    storage::partitions,
};

/// The variables that the specification of UEFI defines.
const GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
/// Kept without power, and there for the firmware as well as for a running system.
const ATTRIBUTES: u32 = 7;
const LIMIT: usize = 16 << 20;

pub struct EfiVars {
    files: MemFs,
}

// All that only looks, or that belongs to open files.
impl Deref for EfiVars {
    type Target = MemFs;

    fn deref(&self) -> &MemFs {
        &self.files
    }
}

impl DerefMut for EfiVars {
    fn deref_mut(&mut self) -> &mut MemFs {
        &mut self.files
    }
}

impl From<FirmwareError> for VfsError {
    fn from(err: FirmwareError) -> Self {
        match err {
            FirmwareError::Missing => Self::NoDevice,
            FirmwareError::NotFound => Self::NotFound,
            FirmwareError::Failed => Self::Io,
        }
    }
}

impl EfiVars {
    pub fn mount() -> FsResult<Self> {
        let root = FileMetadata::new(ROOT_UID, ROOT_GID, 0o755);
        let mut files = MemFs::new(root, LIMIT);
        for variable in firmware::variables()? {
            let Some(name) = file_name(&variable) else {
                continue;
            };
            // One that cannot be read does not hide the others.
            let Ok((attributes, data)) = firmware::variable(&variable) else {
                continue;
            };
            let ino = files.create(files.root(), &name, &new_file())?;
            files.write(ino, 0, &attributes.to_le_bytes())?;
            files.write(ino, 4, &data)?;
        }
        Ok(Self { files })
    }

    fn name_of(&self, ino: Ino) -> FsResult<String> {
        let mut entries = self.files.list(self.files.root())?.into_iter();
        let found = entries.find(|entry| entry.ino == ino);
        found.map(|entry| entry.name).ok_or(VfsError::NotFound)
    }

    /// Replaces a variable. All of it comes at once.
    pub fn write(&mut self, ino: Ino, offset: u64, input: &[u8]) -> FsResult<usize> {
        let name = changeable(&self.name_of(ino)?)?;
        let Some((attributes, data)) = input.split_first_chunk() else {
            return Err(VfsError::Invalid);
        };
        if offset != 0 || data.is_empty() || u32::from_le_bytes(*attributes) != ATTRIBUTES {
            return Err(VfsError::Invalid);
        }
        firmware::set_variable(&name, ATTRIBUTES, data)?;
        self.files.set_size(ino, 0)?;
        self.files.write(ino, 0, input)
    }

    pub fn create(&mut self, directory: Ino, name: &str, node: &NewNode) -> FsResult<Ino> {
        changeable(name)?;
        match node.content {
            NewContent::File => self.files.create(directory, name, &new_file()),
            _ => Err(VfsError::NotOwner),
        }
    }

    pub fn unlink(&mut self, directory: Ino, name: &str) -> FsResult<()> {
        let ino = self.files.lookup(directory, name)?;
        let ino = ino.ok_or(VfsError::NotFound)?;
        let variable = changeable(name)?;
        // It is empty before the first write.
        if self.files.info(ino)?.size > 0 {
            match firmware::set_variable(&variable, ATTRIBUTES, &[]) {
                Ok(()) | Err(FirmwareError::NotFound) => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.files.unlink(directory, name)
    }

    /// Shells empty a file before they write. The old contents stay until then.
    pub fn set_size(&mut self, _ino: Ino, size: u64) -> FsResult<()> {
        if size == 0 {
            Ok(())
        } else {
            Err(VfsError::Invalid)
        }
    }

    // What makes no sense for variables.

    pub fn allocate(&mut self, _ino: Ino, _start: u64, _end: u64) -> FsResult<u64> {
        Err(VfsError::Invalid)
    }

    pub fn punch(&mut self, _ino: Ino, _start: u64, _end: u64) -> FsResult<u64> {
        Err(VfsError::Invalid)
    }

    pub fn link(&mut self, _directory: Ino, _name: &str, _ino: Ino) -> FsResult<()> {
        Err(VfsError::NotOwner)
    }

    pub fn remove_directory(&mut self, _directory: Ino, _name: &str) -> FsResult<()> {
        Err(VfsError::NotDirectory)
    }

    pub fn rename(&mut self, _: Ino, _: &str, _: Ino, _: &str) -> FsResult<()> {
        Err(VfsError::NotOwner)
    }
}

fn new_file() -> NewNode<'static> {
    NewNode {
        content: NewContent::File,
        owner: ROOT_UID,
        group: ROOT_GID,
        mode: 0o644,
    }
}

fn file_name(variable: &VariableName) -> Option<String> {
    let units = variable.name.strip_suffix(&[0])?;
    let name = String::from_utf16(units).ok()?;
    let name = format!("{name}-{}", partitions::guid_text(&variable.vendor));
    let is_usable = name.len() <= NAME_MAX && !name.contains(['/', '\0']);
    is_usable.then_some(name)
}

/// The variable for the name of a file, if it may be changed.
fn changeable(file: &str) -> FsResult<VariableName> {
    let name = file
        .strip_suffix(GLOBAL)
        .and_then(|name| name.strip_suffix('-'));
    let name = name.ok_or(VfsError::NotOwner)?;
    let is_entry = |number: &str| {
        let is_digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'A'..=b'F');
        number.len() == 4 && number.bytes().all(is_digit)
    };
    let is_allowed =
        matches!(name, "BootOrder" | "BootNext") || name.strip_prefix("Boot").is_some_and(is_entry);
    if !is_allowed {
        return Err(VfsError::NotOwner);
    }
    let vendor: Option<Vendor> = partitions::parse_guid(GLOBAL);
    Ok(VariableName {
        name: name.encode_utf16().chain([0]).collect::<Vec<u16>>(),
        vendor: vendor.ok_or(VfsError::Invalid)?,
    })
}

pub fn self_test() -> bool {
    let file = |name: &str| format!("{name}-{GLOBAL}");
    let is_known = changeable(&file("Boot00AF"))
        .is_ok_and(|variable| file_name(&variable) == Some(file("Boot00AF")));
    let others = ["Boot00af", "Boot1", "Boot00000", "SecureBoot", "PK", ""];
    is_known && others.iter().all(|name| changeable(&file(name)).is_err())
}
