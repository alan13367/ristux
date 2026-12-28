//! Writing loose objects.
//!
//! The library gets new memory for compressing each of them, which takes longer than all of the rest
//! for small files, and has one thread. Here, all CPUs work when there are many.

use std::{
    cell::RefCell,
    fs::{self, File},
    io::{self, ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process,
    sync::atomic::{AtomicU32, Ordering},
};

use gix::{
    ObjectId,
    objs::{Kind, Write as _, compute_hash, encode::loose_header},
    zlib::{
        Compression, Status,
        stream::deflate::{Compress, FlushCompress},
    },
};

use crate::{
    crowd::{ALONE, Crowd, MOST_BYTES, Pieces},
    repository::Git,
    stop::{Result, fatal},
};

struct Writer {
    place: PathBuf,
    compress: Compress,
    /// What is written. Stays for the next object.
    out: Vec<u8>,
}

impl Writer {
    fn new(place: PathBuf, level: Compression) -> Self {
        Self {
            place,
            compress: Compress::new(level),
            out: Vec::new(),
        }
    }

    fn write(&mut self, kind: Kind, data: &[u8], id: ObjectId) -> io::Result<()> {
        let len = self.compress(kind, data)?;
        let name = id.to_string();
        let above = self.place.join(&name[..2]);
        let (part, mut file) = loop {
            // `git gc` removes files with such names that somebody has left.
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let part = above.join(format!("tmp_obj_{}_{number}", process::id()));
            let mut options = File::options();
            match options.write(true).create_new(true).mode(0o444).open(&part) {
                Ok(file) => break (part, file),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) if err.kind() == ErrorKind::NotFound => match fs::create_dir(&above) {
                    Err(err) if err.kind() != ErrorKind::AlreadyExists => return Err(err),
                    _ => {}
                },
                Err(err) => return Err(err),
            }
        };
        let result = file
            .write_all(&self.out[..len])
            .and_then(|()| fs::rename(&part, above.join(&name[2..])));
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result
    }

    /// Fills `out`, and says how much of it counts.
    fn compress(&mut self, kind: Kind, data: &[u8]) -> io::Result<usize> {
        self.compress.reset();
        let head = loose_header(kind, data.len() as u64);
        let mut len = 0;
        for (mut rest, flush) in [
            (&head[..], FlushCompress::None),
            (data, FlushCompress::Finish),
        ] {
            loop {
                if self.out.len() - len < 512 {
                    self.out.resize((len * 2).max(16 << 10), 0);
                }
                let (taken, made) = (self.compress.total_in(), self.compress.total_out());
                let status = self
                    .compress
                    .compress(rest, &mut self.out[len..], flush)
                    .map_err(|err| io::Error::other(err.to_string()))?;
                rest = &rest[(self.compress.total_in() - taken) as usize..];
                len += (self.compress.total_out() - made) as usize;
                let is_done = match flush {
                    FlushCompress::Finish => status == Status::StreamEnd,
                    _ => rest.is_empty(),
                };
                if is_done {
                    break;
                }
            }
        }
        Ok(len)
    }
}

/// Files that are kept together.
#[derive(Default)]
struct Many {
    count: usize,
    crowd: Option<Crowd<(ObjectId, Vec<u8>), io::Result<()>>>,
}

#[derive(Default)]
pub struct Objects {
    writer: RefCell<Option<Writer>>,
    many: RefCell<Option<Many>>,
}

impl Git {
    fn writer(&self) -> Writer {
        let place = self.repo.objects.store_ref().path().to_owned();
        Writer::new(place, self.repo.loose_compression())
    }

    /// Writes an object, unless it is there.
    pub fn keep(&self, kind: Kind, data: &[u8]) -> Result<ObjectId> {
        let id = compute_hash(self.repo.object_hash(), kind, data)?;
        if !self.repo.objects.exists_without_refresh(&id) {
            self.write(kind, data, id)?;
        }
        Ok(id)
    }

    fn write(&self, kind: Kind, data: &[u8], id: ObjectId) -> Result {
        let is_shared = || self.setting("core.sharedRepository").is_some();
        let result = match &mut *self.objects.writer.borrow_mut() {
            Some(writer) => writer.write(kind, data, id).map_err(|err| err.to_string()),
            // The library knows which permissions this means.
            None if is_shared() => {
                let written = self.repo.objects.write_buf(kind, data);
                written.map(drop).map_err(|err| err.to_string())
            }
            none => {
                let writer = none.insert(self.writer());
                writer.write(kind, data, id).map_err(|err| err.to_string())
            }
        };
        result.or_else(|err| fatal(format!("unable to write object: {err}")))
    }

    /// The same for a file of the working tree. Inside of `keep_many`, it can still be on its way.
    pub fn keep_file(&self, data: Vec<u8>) -> Result<ObjectId> {
        let mut many = self.objects.many.borrow_mut();
        let Some(many) = &mut *many else {
            return self.keep(Kind::Blob, &data);
        };
        let id = compute_hash(self.repo.object_hash(), Kind::Blob, &data)?;
        if self.repo.objects.exists_without_refresh(&id) {
            return Ok(id);
        }
        many.count += 1;
        let is_alone = many.count <= ALONE || data.len() > MOST_BYTES;
        if is_alone || self.setting("core.sharedRepository").is_some() {
            self.write(Kind::Blob, &data, id)?;
            return Ok(id);
        }
        if many.crowd.is_none() {
            many.crowd = Some(Crowd::new(|| {
                let mut writer = self.writer();
                move |pieces: Pieces<(ObjectId, Vec<u8>)>| {
                    let mut result = Ok(());
                    for (id, data) in pieces.flatten() {
                        if result.is_ok() {
                            result = writer.write(Kind::Blob, &data, id);
                        }
                    }
                    result
                }
            })?);
        }
        if let Some(crowd) = &mut many.crowd {
            let len = data.len();
            crowd.add((id, data), len);
        }
        Ok(id)
    }

    /// Lets something keep many files. All of them are there afterwards, or it is an error.
    pub fn keep_many<T>(&self, act: impl FnOnce() -> Result<T>) -> Result<T> {
        self.objects.many.replace(Some(Many::default()));
        let result = act();
        let many = self.objects.many.take().unwrap_or_default();
        let written = many.crowd.map(Crowd::finish).unwrap_or_default();
        let result = result?;
        match written.into_iter().find_map(io::Result::err) {
            None => Ok(result),
            Some(err) => fatal(format!("unable to write object: {err}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_can_be_read_again() {
        let place = std::env::temp_dir().join(format!("objects-{}", process::id()));
        fs::create_dir_all(&place).unwrap();
        let hash = gix::hash::Kind::Sha1;
        let mut writer = Writer::new(place.clone(), Compression::BEST_SPEED);
        let mut seed = 1u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 24) as u8
        };
        // What cannot be compressed gets longer, and needs more room than is there at first.
        for len in [0, 1, 100, 5000, 16 << 10, 300_000] {
            let text = b"some text that repeats itself\n".repeat(len / 30 + 1);
            let noise: Vec<u8> = (0..len).map(|_| noise()).collect();
            for data in [&text[..len], &noise] {
                let id = compute_hash(hash, Kind::Blob, data).unwrap();
                writer.write(Kind::Blob, data, id).unwrap();
                // A second time is no error.
                writer.write(Kind::Blob, data, id).unwrap();
                let store = gix::odb::loose::Store::at(&place, hash);
                let mut out = Vec::new();
                let found = store.try_find(&id, &mut out).unwrap().unwrap();
                assert!(found.kind == Kind::Blob && found.data == data, "{len}");
            }
        }
        let names = fs::read_dir(&place)
            .unwrap()
            .map(|entry| entry.unwrap().path());
        let files = names.flat_map(|above| fs::read_dir(above).unwrap());
        assert!(files.flatten().all(|file| file.file_name().len() == 38));
        fs::remove_dir_all(&place).unwrap();
        assert!(writer.write(Kind::Blob, b"x", hash.null()).is_err());
    }
}
