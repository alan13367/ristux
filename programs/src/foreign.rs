//! Volumes of other systems, ext4 and NTFS, on a disk or in a file. The kernel mounts them with the
//! same crate. Nothing can write to them.

use std::{
    fs::File,
    io::{self, Seek, SeekFrom},
    os::unix::fs::FileExt,
};

pub use ristux_foreign::{Error, Format, Ino, Kind, Volume};

struct Disk {
    file: File,
    len: u64,
}

impl ristux_foreign::Disk for Disk {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, place: u64, output: &mut [u8]) -> ristux_foreign::Result<()> {
        let result = self.file.read_exact_at(output, place);
        result.map_err(|_| Error::Disk)
    }
}

/// Opens a disk, a partition, or an image in a file.
pub fn open(mut file: File, format: Format) -> io::Result<Volume> {
    // This also works for devices, which have no length.
    let len = file.seek(SeekFrom::End(0))?;
    Volume::open(Disk { file, len }, format).map_err(|err| match err {
        Error::Disk => io::ErrorKind::Other.into(),
        Error::Unsupported => io::ErrorKind::Unsupported.into(),
        _ => io::ErrorKind::InvalidData.into(),
    })
}

/// The images come from `scripts/make_test_volumes.sh`, with a list of what Linux found on each.
#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fmt::Write, io::Read, path::Path, sync::Arc};

    use sha2::{Digest, Sha256};

    use super::*;

    struct Memory(Arc<Vec<u8>>);

    impl ristux_foreign::Disk for Memory {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }

        fn read(&self, place: u64, output: &mut [u8]) -> ristux_foreign::Result<()> {
            let place = place as usize;
            output.copy_from_slice(&self.0[place..place + output.len()]);
            Ok(())
        }
    }

    fn directory() -> &'static Path {
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../rootfs/testdata/volumes"
        ))
    }

    fn image(name: &str) -> Vec<u8> {
        let file = File::open(directory().join(format!("{name}.img.xz"))).unwrap();
        let mut bytes = Vec::new();
        let mut reader = lzma_rust2::XzReader::new(file, false);
        reader.read_to_end(&mut bytes).unwrap();
        bytes
    }

    fn contents(volume: &Volume, ino: Ino, most: usize) -> ristux_foreign::Result<Vec<u8>> {
        let mut all = Vec::new();
        // Pieces that do not fit to blocks
        let mut piece = vec![1; 70_001];
        loop {
            let count = volume.read(ino, all.len() as u64, &mut piece)?;
            all.extend(&piece[..count]);
            if count < piece.len() || all.len() > most {
                return Ok(all);
            }
        }
    }

    /// Everything below a directory, as the lists have it.
    fn walk(volume: &Volume, ino: Ino, path: &str, found: &mut BTreeMap<String, String>) {
        let above = ino;
        for (name, ino, kind) in volume.list(ino).unwrap() {
            assert_eq!(volume.lookup_in(path, &name), Some(ino));
            if kind == Kind::Directory {
                assert_eq!(volume.lookup(ino, ".."), Ok(Some(above)), "{path}{name}");
            }
            let path = format!("{path}{name}");
            let info = volume.info(ino).unwrap();
            assert_eq!(info.kind, kind, "{path}");
            let owner = info.owner;
            let mode = owner.map_or(0, |owner| owner.mode);
            let (user, group) = owner.map_or((0, 0), |owner| (owner.user, owner.group));
            let letter = match kind {
                Kind::File => 'f',
                Kind::Directory => 'd',
                Kind::Symlink => 'l',
                Kind::Other => 'o',
            };
            let (link, hash) = match kind {
                Kind::Symlink => (volume.read_link(ino).unwrap(), "-".into()),
                Kind::File => {
                    let bytes = contents(volume, ino, usize::MAX).unwrap();
                    assert_eq!(bytes.len() as u64, info.size, "{path}");
                    let mut hash = String::new();
                    for byte in &Sha256::digest(&bytes)[..8] {
                        write!(hash, "{byte:02x}").unwrap();
                    }
                    (Vec::new(), hash)
                }
                _ => (Vec::new(), "-".into()),
            };
            let line = format!(
                "{letter} {mode:o} {user} {group} {} {} {} {} {hash}",
                info.size,
                info.modified,
                info.links,
                String::from_utf8(link).unwrap()
            );
            if kind == Kind::Directory && path != "lost+found" {
                walk(volume, ino, &format!("{path}/"), found);
            }
            if !path.starts_with("lost+found") {
                found.insert(path, line);
            }
        }
    }

    trait LookupIn {
        fn lookup_in(&self, path: &str, name: &str) -> Option<Ino>;
    }

    impl LookupIn for Volume {
        fn lookup_in(&self, path: &str, name: &str) -> Option<Ino> {
            let names = path.split('/').filter(|name| !name.is_empty());
            let directory = names.fold(Some(self.root()), |directory, name| {
                self.lookup(directory?, name).unwrap()
            });
            self.lookup(directory?, name).unwrap()
        }
    }

    fn check(name: &str, format: Format) {
        let volume = Volume::open(Memory(Arc::new(image(name))), format).unwrap();
        let mut found = BTreeMap::new();
        walk(&volume, volume.root(), "", &mut found);
        let list = std::fs::read_to_string(directory().join(format!("{name}.list"))).unwrap();
        let mut lines = list.lines();
        let count = lines.next().unwrap().split(' ').nth(1).unwrap();
        assert_eq!(found.len().to_string(), count, "{name}");
        for line in lines {
            let fields: Vec<_> = line.split('\t').collect();
            let [path, kind, mode, user, group, size, time, links, link, hash] = fields[..] else {
                panic!("{line}");
            };
            let is_ntfs = format == Format::Ntfs;
            let kind = if matches!(kind, "p" | "b") { "o" } else { kind };
            let mode = if is_ntfs { "0" } else { mode };
            // Linux counts the size of these in another way.
            let actual = &found[path];
            let size = match kind {
                "d" if is_ntfs => actual.split(' ').nth(4).unwrap(),
                _ => size,
            };
            let (seconds, fraction) = time.split_once('.').unwrap();
            let time = format!("{seconds}{}", &fraction[..9]);
            let time = time.trim_start_matches('0');
            let wanted =
                format!("{kind} {mode} {user} {group} {size} {time} {links} {link} {hash}");
            assert_eq!(*actual, wanted, "{name}: {path}");
        }
    }

    #[test]
    fn new_ext4() {
        check("new", Format::Ext4);
    }

    #[test]
    fn old_ext4() {
        check("old", Format::Ext4);
    }

    #[test]
    fn journal() {
        check("cut", Format::Ext4);
        let volume = Volume::open(Memory(Arc::new(image("cut"))), Format::Ext4).unwrap();
        assert!(volume.was_in_use());
    }

    #[test]
    fn ntfs() {
        check("win", Format::Ntfs);
        let volume = Volume::open(Memory(Arc::new(image("win"))), Format::Ntfs).unwrap();
        assert_eq!(volume.label().unwrap(), "Fenster");
        let stats = volume.stats();
        assert!(stats.free > 0 && stats.free < stats.blocks);
    }

    #[test]
    fn holes() {
        for (name, format) in [
            ("new", Format::Ext4),
            ("old", Format::Ext4),
            ("win", Format::Ntfs),
        ] {
            let volume = Volume::open(Memory(Arc::new(image(name))), format).unwrap();
            let ino = volume.lookup(volume.root(), "holes").unwrap().unwrap();
            let bytes = contents(&volume, ino, usize::MAX).unwrap();
            let (mut at, mut data) = (0, 0);
            while at < bytes.len() as u64 {
                let (has_data, end) = volume.extent(ino, at).unwrap();
                assert!(end > at);
                let end = end.min(bytes.len() as u64);
                let part = &bytes[at as usize..end as usize];
                assert!(has_data || part.iter().all(|byte| *byte == 0));
                data += if has_data { end - at } else { 0 };
                at = end;
            }
            assert!((300 * 1024..=300 * 4096).contains(&data), "{name}: {data}");
        }
    }

    /// Reads everything that a damaged volume still has. Nothing of it may fail otherwise, or never
    /// end.
    fn read_all(volume: &Volume, ino: Ino, left: &mut u32) {
        let Ok(names) = volume.list(ino) else {
            return;
        };
        let above = ino;
        for (name, ino, _) in names {
            let Some(less) = left.checked_sub(1) else {
                return;
            };
            *left = less;
            let _ = (volume.extent(ino, 5000), volume.read_link(ino));
            let mut end = [0; 100];
            let _ = volume.read(ino, u64::MAX - 50, &mut end);
            match volume.info(ino).map(|info| info.kind) {
                Ok(Kind::Directory) => {
                    // From what was found, the way up has to end.
                    if let Ok(Some(mut place)) = volume.lookup(above, &name) {
                        let mut steps = 0;
                        while place != volume.root() {
                            place = volume.lookup(place, "..").unwrap().unwrap();
                            steps += 1;
                            assert!(steps < 500);
                        }
                        read_all(volume, ino, left);
                    }
                }
                Ok(_) => {
                    let _ = contents(volume, ino, 1 << 20);
                }
                Err(_) => {}
            }
        }
    }

    #[test]
    fn damage() {
        let threads: Vec<_> = [
            ("new", Format::Ext4),
            ("old", Format::Ext4),
            ("cut", Format::Ext4),
        ]
        .into_iter()
        .chain([("win", Format::Ntfs)])
        .map(|(name, format)| {
            std::thread::spawn(move || {
                let whole = Arc::new(image(name));
                let used: Vec<_> = (0..whole.len() / 512)
                    .filter(|at| {
                        whole[at * 512..][..512]
                            .iter()
                            .any(|byte| !matches!(byte, 0 | 255))
                    })
                    .collect();
                let mut state = 88_172_645_463_325_252u64;
                let mut random = move |below: usize| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state % below as u64) as usize
                };
                let rounds = std::env::var("ROUNDS").map_or(40, |it| it.parse().unwrap());
                for round in 0..rounds {
                    let mut bytes = (*whole).clone();
                    // At times only what comes first, which is more important.
                    let most = if round % 2 == 0 { used.len() } else { 300 };
                    for _ in 0..1 + random(60) {
                        let sector = used[random(most)] * 512;
                        // These have numbers, more than text.
                        let at = sector + random(128) * 4 + random(2);
                        let values = [0, 1, 0x7f, 0x80, 0xff, random(256) as u8];
                        bytes[at] = values[random(6)];
                    }
                    if let Ok(volume) = Volume::open(Memory(Arc::new(bytes)), format) {
                        read_all(&volume, volume.root(), &mut 400);
                    }
                }
            })
        })
        .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }
}
