//! Volumes of other systems: ext4 as Linux has it, and NTFS of Windows. They can only be read, and
//! nothing here can write to them.
//!
//! What a volume is on comes from outside, so that the kernel, programs, and tests can use this.
//! Everything on a volume can be wrong, also on purpose. So each number is checked where it is
//! used, and nothing goes on longer than a volume of its size can need.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::{cell::RefCell, ops::ControlFlow};

mod ext4;
mod journal;
mod lznt1;
mod ntfs;
mod store;

use ext4::Ext4;
use ntfs::Ntfs;
use store::Store;

/// The number of a file on its volume.
pub type Ino = u64;

/// So many names of directories are kept in memory.
const MOST_NAMES: usize = 100_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    NotFound,
    NotDirectory,
    IsDirectory,
    /// Something is not known here, such as a file that is encrypted.
    Unsupported,
    /// This is another file system.
    Unknown,
    Damaged,
    NoMemory,
    Disk,
}

pub type Result<T> = core::result::Result<T, Error>;

/// Where a volume is.
pub trait Disk {
    /// In bytes
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read(&self, place: u64, output: &mut [u8]) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    /// A device, pipe, or socket
    Other,
}

/// What is known about a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Info {
    pub ino: Ino,
    pub kind: Kind,
    /// Who it belongs to, and the rights. NTFS says that in another way, which is not read.
    pub owner: Option<Owner>,
    /// Windows has this note.
    pub is_read_only: bool,
    pub size: u64,
    /// What it takes on the disk, in bytes.
    pub room: u64,
    pub links: u32,
    /// Nanoseconds since 1970
    pub accessed: u64,
    pub modified: u64,
    pub changed: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Owner {
    pub user: u32,
    pub group: u32,
    pub mode: u16,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub block_bytes: u64,
    pub blocks: u64,
    pub free: u64,
    pub files: u64,
    pub files_free: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Ext4,
    Ntfs,
}

type Visit<'a> = &'a mut dyn FnMut(&str, Ino, Kind) -> ControlFlow<()>;

/// What each format has to know.
trait Reader {
    fn root(&self) -> Ino;
    fn stats(&self) -> Stats;
    fn label(&self) -> Result<String>;
    /// Whether another system has not finished its work here.
    fn was_in_use(&self) -> bool;
    fn info(&self, ino: Ino) -> Result<Info>;
    /// Calls the function for each name, without `.` and `..`.
    fn visit(&self, directory: Ino, visit: Visit) -> Result<()>;
    /// The directory above another one. The disk can say anything here.
    fn parent(&self, directory: Ino) -> Result<Ino>;
    /// Returns less than the length only at the end.
    fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize>;
    fn read_link(&self, ino: Ino) -> Result<Vec<u8>>;
    /// Whether there is something at a place in a file, and how far that goes on.
    fn extent(&self, ino: Ino, offset: u64) -> Result<(bool, u64)>;
}

type Names = BTreeMap<String, (Ino, Kind)>;

#[derive(Default)]
struct Listings {
    names: BTreeMap<Ino, Arc<Names>>,
    count: usize,
}

pub struct Volume {
    format: Format,
    reader: Box<dyn Reader + Send>,
    listings: RefCell<Listings>,
}

impl Volume {
    pub fn open(disk: impl Disk + Send + 'static, format: Format) -> Result<Self> {
        let store = Store::new(disk);
        let reader: Box<dyn Reader + Send> = match format {
            Format::Ext4 => Box::new(Ext4::open(store)?),
            Format::Ntfs => Box::new(Ntfs::open(store)?),
        };
        let volume = Self {
            format,
            reader,
            listings: RefCell::default(),
        };
        match volume.info(volume.root())?.kind {
            Kind::Directory => Ok(volume),
            _ => Err(Error::Damaged),
        }
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn root(&self) -> Ino {
        self.reader.root()
    }

    pub fn stats(&self) -> Stats {
        self.reader.stats()
    }

    pub fn label(&self) -> Result<String> {
        self.reader.label()
    }

    /// Whether the other system was not turned off properly, or only sleeps.
    pub fn was_in_use(&self) -> bool {
        self.reader.was_in_use()
    }

    pub fn info(&self, ino: Ino) -> Result<Info> {
        self.reader.info(ino)
    }

    pub fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> Result<usize> {
        self.reader.read(ino, offset, output)
    }

    pub fn read_link(&self, ino: Ino) -> Result<Vec<u8>> {
        self.reader.read_link(ino)
    }

    pub fn extent(&self, ino: Ino, offset: u64) -> Result<(bool, u64)> {
        self.reader.extent(ino, offset)
    }

    /// Reads a directory, unless it is still known. A very large one is not kept.
    fn names(&self, directory: Ino) -> Result<Option<Arc<Names>>> {
        if let Some(names) = self.listings.borrow().names.get(&directory) {
            return Ok(Some(Arc::clone(names)));
        }
        let mut names = Names::new();
        let mut is_too_large = false;
        self.reader.visit(directory, &mut |name, ino, kind| {
            is_too_large = names.len() >= MOST_NAMES;
            if is_too_large {
                return ControlFlow::Break(());
            }
            names.insert(name.into(), (ino, kind));
            ControlFlow::Continue(())
        })?;
        if is_too_large {
            return Ok(None);
        }
        let mut listings = self.listings.borrow_mut();
        if listings.count + names.len() > MOST_NAMES || listings.names.len() >= 1024 {
            *listings = Listings::default();
        }
        listings.count += names.len();
        let names = Arc::new(names);
        listings.names.insert(directory, Arc::clone(&names));
        Ok(Some(names))
    }

    /// Finds a file in a directory. `..` leads to the one above it.
    ///
    /// A directory is only found in the one that it names as the one above. So from everything that
    /// was found, the way up ends at the root, also on a disk that was made to do harm.
    pub fn lookup(&self, directory: Ino, name: &str) -> Result<Option<Ino>> {
        if name == ".." {
            return self.reader.parent(directory).map(Some);
        }
        let Some(ino) = self.find(directory, name)? else {
            return Ok(None);
        };
        let is_directory = self.info(ino)?.kind == Kind::Directory;
        if is_directory && self.reader.parent(ino)? != directory {
            return Err(Error::Damaged);
        }
        Ok(Some(ino))
    }

    fn find(&self, directory: Ino, name: &str) -> Result<Option<Ino>> {
        if let Some(names) = self.names(directory)? {
            return Ok(names.get(name).map(|(ino, _)| *ino));
        }
        let mut found = None;
        self.reader.visit(directory, &mut |known, ino, _| {
            if known != name {
                return ControlFlow::Continue(());
            }
            found = Some(ino);
            ControlFlow::Break(())
        })?;
        Ok(found)
    }

    pub fn list(&self, directory: Ino) -> Result<Vec<(String, Ino, Kind)>> {
        if let Some(names) = self.names(directory)? {
            let names = names.iter();
            return Ok(names
                .map(|(name, (ino, kind))| (name.clone(), *ino, *kind))
                .collect());
        }
        let mut names = Vec::new();
        self.reader.visit(directory, &mut |name, ino, kind| {
            names.push((name.into(), ino, kind));
            ControlFlow::Continue(())
        })?;
        Ok(names)
    }
}

/// Whether a file can have this name here.
fn is_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// A number with the lowest byte first.
fn number(bytes: &[u8], at: usize, len: usize) -> Result<u64> {
    let bytes = part(bytes, at, len)?.iter().rev();
    Ok(bytes.fold(0, |value, byte| value << 8 | u64::from(*byte)))
}

fn part(bytes: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    let end = at.checked_add(len).ok_or(Error::Damaged)?;
    bytes.get(at..end).ok_or(Error::Damaged)
}

fn buffer(len: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}
