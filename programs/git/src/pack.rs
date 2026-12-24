//! Many objects in one file, as they are sent and kept.

use std::{
    collections::HashSet,
    io::{BufRead, Write},
    path::PathBuf,
    sync::atomic::AtomicBool,
};

use gix::{ObjectId, bstr::ByteSlice, objs::Kind};
use gix_pack::data::output;

use crate::{
    changes::Filter,
    meter::Meter,
    repository::Git,
    revisions::Walk,
    stop::{Result, fatal},
};

impl Git {
    /// All objects that are reached from some, but not from others: what has to be sent.
    pub fn objects_between(
        &self,
        wanted: &[ObjectId],
        known: &[ObjectId],
    ) -> Result<Vec<ObjectId>> {
        Ok(self.objects_and_edge(wanted, known)?.0)
    }

    /// The same, and the commits that must be there for them.
    pub fn objects_and_edge(
        &self,
        wanted: &[ObjectId],
        known: &[ObjectId],
    ) -> Result<(Vec<ObjectId>, Vec<ObjectId>)> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let mut commits = Vec::new();
        for id in wanted {
            let mut id = *id;
            // A tag is an object of its own.
            loop {
                match self.kind(id)? {
                    Kind::Tag => {
                        if seen.insert(id) {
                            found.push(id);
                        }
                        let object = self.repo.find_object(id)?.detach();
                        id = ByteSlice::lines(&object.data[..])
                            .next()
                            .and_then(|line| {
                                ObjectId::from_hex(line.strip_prefix(b"object ")?).ok()
                            })
                            .unwrap_or(id);
                    }
                    Kind::Commit => {
                        commits.push(id);
                        break;
                    }
                    _ => {
                        if seen.insert(id) {
                            found.push(id);
                        }
                        break;
                    }
                }
            }
        }
        let mut hidden = Vec::new();
        for id in known {
            if let Ok(id) = self.peel(*id)
                && self.kind(id)? == Kind::Commit
            {
                hidden.push(id);
            }
        }
        if commits.is_empty() {
            return Ok((found, Vec::new()));
        }
        let mut all = Filter::new(self, &[])?;
        let mut walk = Walk::new(self, &mut all)?;
        walk.needs_parents = true;
        walk.start(&commits, &hidden)?;
        let mut new = Vec::new();
        let mut inside = HashSet::new();
        while let Some(reached) = walk.next()? {
            inside.insert(reached.id);
            new.push(reached.id);
        }
        // The other side has the files of the commits at the edge.
        let mut edge = Vec::new();
        for id in &new {
            let parents = self.info(*id)?.parents;
            edge.extend(parents.into_iter().filter(|id| !inside.contains(id)));
        }
        edge.sort();
        edge.dedup();
        edge.retain(|id| self.repo.has_object(*id));
        found.extend(&new);
        let objects = self.objects_of(&new, &edge)?;
        found.extend(objects.into_iter().map(|(id, _)| id));
        Ok((found, edge))
    }

    /// Writes objects as one pack. Those that are in a pack here already stay as they are.
    pub fn write_pack(
        &self,
        objects: Vec<ObjectId>,
        output: &mut dyn Write,
        meter: &Meter,
    ) -> Result {
        let mut database = self.repo.objects.clone().into_inner();
        database.prevent_pack_unload();
        database.ignore_replacements = true;
        let interrupt = AtomicBool::new(false);
        let (counts, _) = output::count::objects_unthreaded(
            &database,
            &mut objects.into_iter().map(Ok),
            &gix::progress::Discard,
            &interrupt,
            output::count::objects::ObjectExpansion::AsIs,
        )?;
        let count = counts.len();
        let entries = output::entry::iter_from_counts(
            counts,
            database,
            Box::new(gix::progress::Discard),
            output::entry::iter_from_counts::Options {
                thread_limit: None,
                ..Default::default()
            },
        )?;
        let meter = meter.part("Writing objects", count);
        let entries = gix::parallel::InOrderIter::from(entries).map(|chunk| {
            if let Ok(chunk) = &chunk {
                meter.add(chunk.len());
            }
            chunk
        });
        let hash = self.repo.object_hash();
        let version = gix_pack::data::Version::V2;
        let writer =
            output::bytes::FromEntriesIter::new(entries, output, count as u32, version, hash);
        for written in writer {
            written?;
        }
        meter.end();
        Ok(())
    }

    /// Keeps the objects of a pack that comes in, and gives the name of its file.
    pub fn read_pack(&self, input: &mut dyn BufRead, meter: &Meter) -> Result<Option<PathBuf>> {
        let mut head = [0; 12];
        input.read_exact(&mut head)?;
        if &head[..4] != b"PACK" {
            return fatal("protocol error: bad pack header");
        }
        let count = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
        if count == 0 {
            // Only the sum follows. The other side may go on afterwards.
            input.read_exact(&mut [0; 20])?;
            return Ok(None);
        }
        let mut input =
            std::io::BufReader::with_capacity(1 << 16, std::io::Read::chain(&head[..], input));
        let place = self.repo.objects.store_ref().path().join("pack");
        std::fs::create_dir_all(&place)?;
        let written = gix_pack::Bundle::write_to_directory(
            &mut input,
            Some(&place),
            &mut meter.of_pack(count as usize),
            &AtomicBool::new(false),
            Some(self.repo.objects.clone()),
            self.repo.object_hash(),
            gix_pack::bundle::write::Options::default(),
        )?;
        // It keeps the pack from being cleaned up while nothing leads to it, which nobody does.
        if let Some(keep) = written.keep_path {
            std::fs::remove_file(keep)?;
        }
        Ok(written.data_path)
    }
}
