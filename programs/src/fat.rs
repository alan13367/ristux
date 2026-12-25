//! Volumes with FAT and exFAT on a disk or in a file, for programs that read, make, and check
//! them. The kernel mounts them with the same crate.

use std::{cell::RefCell, fs::File, io, os::unix::fs::FileExt, sync::Arc};

pub use ristux_fat::{Error, Kind, Report, Wanted, make};

/// A disk, a partition, or an image in a file.
pub struct Disk {
    file: File,
    len: u64,
    /// The crate only knows that something went wrong.
    problem: RefCell<Option<io::Error>>,
}

impl Disk {
    pub fn new(file: File) -> io::Result<Self> {
        use std::io::Seek;
        // This also works for devices, which have no length.
        let len = (&file).seek(io::SeekFrom::End(0))?;
        Ok(Self {
            file,
            len,
            problem: RefCell::default(),
        })
    }

    pub fn problem(&self) -> Option<io::Error> {
        self.problem.take()
    }

    fn done(&self, result: io::Result<()>) -> ristux_fat::Result<()> {
        result.map_err(|err| {
            self.problem.replace(Some(err));
            Error::Disk
        })
    }
}

impl ristux_fat::Disk for Disk {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, place: u64, output: &mut [u8]) -> ristux_fat::Result<()> {
        self.done(self.file.read_exact_at(output, place))
    }

    fn write(&self, place: u64, input: &[u8]) -> ristux_fat::Result<()> {
        self.done(self.file.write_all_at(input, place))
    }

    fn flush(&self) -> ristux_fat::Result<()> {
        self.done(self.file.sync_all())
    }
}

pub struct Page(Box<[u8; ristux_fat::PAGE]>);

impl ristux_fat::Page for Page {
    fn new() -> Option<Self> {
        Some(Self(Box::new([0; _])))
    }

    fn read(&self, start: usize, output: &mut [u8]) {
        output.copy_from_slice(&self.0[start..start + output.len()]);
    }

    fn write(&mut self, start: usize, input: &[u8]) {
        self.0[start..start + input.len()].copy_from_slice(input);
    }
}

pub type Volume = ristux_fat::Volume<Disk, Page>;

/// Opens a volume only to look at it.
pub fn open(file: File) -> Option<Volume> {
    let disk = Arc::new(Disk::new(file).ok()?);
    Volume::open(disk, true, 0).ok()
}

/// The names in a directory, such as `EFI/BOOT`, or nothing if there is none.
pub fn names(volume: &Volume, path: &str) -> Vec<String> {
    let parts = path.split('/').filter(|part| !part.is_empty());
    let directory = parts.fold(Some(ristux_fat::ROOT), |directory, name| {
        volume.lookup(directory?, name).ok()?
    });
    let entries = directory.and_then(|directory| volume.list(directory).ok());
    let entries = entries.unwrap_or_default().into_iter();
    entries
        .map(|(name, ..)| name)
        .filter(|name| name != "." && name != "..")
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories() {
        let path = std::env::temp_dir().join(format!("fat-{}", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(40 << 20).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(open(file.try_clone().unwrap()).is_none());
        let wanted = Wanted {
            kind: Some(Kind::Fat32),
            cluster_bytes: Some(512),
            label: "START",
            serial: 0x1234_5678,
            sector: 512,
            hidden: 2048,
            now: 0,
            ahead: 0,
        };
        let disk = Disk::new(file.try_clone().unwrap()).unwrap();
        make(&disk, &wanted).unwrap();
        let mut volume = Volume::open(Arc::new(disk), false, 0).unwrap();
        let efi = volume.create(ristux_fat::ROOT, "EFI", true, 0).unwrap();
        volume.create(efi, "Microsoft", true, 0).unwrap();
        volume.create(efi, "ubuntu", true, 0).unwrap();
        volume.save().unwrap();

        let volume = open(file.try_clone().unwrap()).unwrap();
        assert_eq!(names(&volume, ""), ["EFI"]);
        assert_eq!(names(&volume, "efi"), ["Microsoft", "ubuntu"]);
        assert!(names(&volume, "EFI/debian").is_empty());
        let content = crate::disks::content(&file).unwrap();
        assert_eq!(
            [content.kind, content.version, content.uuid, content.label],
            ["vfat", "FAT32", "1234-5678", "START"]
        );
    }
}
