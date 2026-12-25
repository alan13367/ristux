//! Looks for damage on a volume that nobody uses, and repairs it.
//!
//! What a directory names counts. Clusters that belong to nothing become free, a cluster that two
//! files have stays with the first one, and sizes follow what is there.

use alloc::{format, string::String, vec::Vec};

use crate::{
    Error, Ino, Kind, ROOT, Result, Root, Run, Volume,
    clusters::{Chain, FIRST},
    disk::{Disk, PAGE, Page, Stage, waiting_pages},
};

/// So many changes are saved together.
const MOST_WAITING: usize = 4096;

/// What a check has found.
#[derive(Debug, Default)]
pub struct Report {
    /// One line for each problem.
    pub problems: Vec<String>,
    /// Those that are not repaired yet.
    pub left: usize,
    pub files: u64,
    pub directories: u64,
    pub used: u64,
}

impl Report {
    fn add(&mut self, text: String) {
        self.problems.push(text);
    }
}

/// A bit for each cluster.
struct Claims(Vec<u64>);

impl Claims {
    fn has(&self, cluster: u32) -> bool {
        self.0[cluster as usize / 64] >> (cluster % 64) & 1 != 0
    }

    fn add(&mut self, cluster: u32) {
        self.0[cluster as usize / 64] |= 1 << (cluster % 64);
    }

    fn remove(&mut self, run: Run) {
        for cluster in run.first..run.end() {
            self.0[cluster as usize / 64] &= !(1 << (cluster % 64));
        }
    }
}

impl<D: Disk, P: Page> Volume<D, P> {
    /// Checks everything. Without `repairs`, nothing is written.
    pub fn check(&mut self, repairs: bool) -> Result<Report> {
        let mut report = Report::default();
        self.is_read_only = false;
        if self.was_marked {
            report.add("it was in use when the computer stopped, or was pulled out".into());
        }
        self.compare_tables(&mut report, repairs)?;
        let words = self.start.count as usize / 64 + 1;
        let mut claims = Vec::new();
        claims
            .try_reserve_exact(words)
            .map_err(|_| Error::NoMemory)?;
        claims.resize(words, 0);
        let mut claims = Claims(claims);
        self.claim_lists(&mut claims)?;
        self.check_directories(&mut claims, &mut report, repairs)?;
        self.check_free(&claims, &mut report, repairs)?;
        if repairs {
            // From now on, saving everything also takes the mark away.
            self.is_marked = true;
            self.was_marked = false;
            self.save()?;
        } else {
            report.left = report.problems.len();
        }
        Ok(report)
    }

    fn save_much(&mut self, repairs: bool) -> Result<()> {
        if !repairs {
            return Ok(());
        }
        self.prepare()?;
        if waiting_pages() < MOST_WAITING {
            return Ok(());
        }
        // The mark stays until the end.
        self.is_marked = true;
        if let Some(work) = self.begin_saving()? {
            let result = work.run();
            self.finish_saving(work, result);
            result?;
        }
        Ok(())
    }

    /// The second table has to say the same as the first one.
    fn compare_tables(&mut self, report: &mut Report, repairs: bool) -> Result<()> {
        let mut parts = [crate::buffer(PAGE)?, crate::buffer(PAGE)?];
        let len = self.start.kind.table_len(self.start.count + FIRST);
        let mut is_same = true;
        let tables = self.start.tables.clone();
        for other in tables.iter().skip(1) {
            let mut done = 0;
            while done < len {
                let count = (len - done).min(PAGE as u64) as usize;
                for (part, table) in parts.iter_mut().zip([tables[0], *other]) {
                    self.store.read(table + done, &mut part[..count])?;
                    // The first two numbers are notes, which some systems only write once.
                    if done == 0 {
                        let notes = self.start.kind.table_len(FIRST) as usize;
                        part[..notes].fill(0xff);
                    }
                }
                if parts[0][..count] != parts[1][..count] {
                    is_same = false;
                    if repairs {
                        let part = &mut parts[0][..count];
                        self.store.read(tables[0] + done, part)?;
                        self.store
                            .write(Stage::Clusters, other + done, part, false)?;
                        self.save_much(repairs)?;
                    }
                }
                done += count as u64;
            }
        }
        if !is_same {
            report.add("the two tables of clusters are different".into());
        }
        Ok(())
    }

    /// The lists of exFAT and the first directory have clusters, too.
    fn claim_lists(&mut self, claims: &mut Claims) -> Result<()> {
        if self.format.kind != Kind::ExFat {
            return Ok(());
        }
        let lists = self.with_listing(ROOT, |listing, _| [listing.bitmap, listing.upper])?;
        for (first, _) in lists.into_iter().flatten() {
            for run in self.runs_of(first)? {
                (run.first..run.end()).for_each(|cluster| claims.add(cluster));
            }
        }
        Ok(())
    }

    /// How many clusters of a chain are right, and whether these are all.
    fn claim(&mut self, chain: Chain, claims: &mut Claims) -> Result<(u32, bool)> {
        if chain.first == 0 {
            return Ok((0, true));
        }
        let clusters = self.clusters.get_mut();
        let mut count = 0;
        loop {
            // One by one, because the rest of the chain can be wrong.
            let most = if chain.fixed.is_some() { u32::MAX } else { 1 };
            let run = match clusters.find(&self.store, chain, count, most) {
                Ok(Some(run)) => run,
                Ok(None) => return Ok((count, true)),
                Err(Error::Damaged) => return Ok((count, false)),
                Err(err) => return Err(err),
            };
            for cluster in run.first..run.end() {
                if claims.has(cluster) {
                    return Ok((count, false));
                }
                claims.add(cluster);
                count += 1;
            }
        }
    }

    fn check_directories(
        &mut self,
        claims: &mut Claims,
        report: &mut Report,
        repairs: bool,
    ) -> Result<()> {
        if let Root::Chain(chain) = self.root {
            let (count, is_whole) = self.claim(chain, claims)?;
            if !is_whole {
                report.add("the first directory is not complete".into());
                if repairs && count > 0 {
                    self.end_chain(chain, count)?;
                }
            }
        }
        // Each with its path, for people.
        let mut waiting: Vec<(Ino, String)> = [(ROOT, String::from("/"))].into();
        while let Some((directory, path)) = waiting.pop() {
            report.directories += 1;
            let names = match self.list(directory) {
                Ok(names) => names,
                Err(Error::Damaged) => {
                    report.add(format!("{path}: cannot be read"));
                    continue;
                }
                Err(err) => return Err(err),
            };
            for (name, ino, is_directory) in names {
                let path = format!("{path}{name}");
                self.save_much(repairs)?;
                match is_directory {
                    true => {
                        if self.check_directory((directory, ino), &path, claims, report, repairs)? {
                            waiting.push((ino, path + "/"));
                        } else if repairs {
                            self.drop_name(directory, &name)?;
                        }
                    }
                    false => {
                        report.files += 1;
                        self.check_file(ino, &path, claims, report, repairs)?;
                    }
                }
            }
            // Those of a large volume would fill the memory.
            self.listings.get_mut().retain(|ino, _| *ino == ROOT);
        }
        Ok(())
    }

    fn end_chain(&mut self, chain: Chain, count: u32) -> Result<()> {
        let clusters = self.clusters.get_mut();
        clusters.end(&mut self.store, chain, count)
    }

    /// Returns whether it is one. Everything else that looks like one has to go.
    fn check_directory(
        &mut self,
        (above, ino): (Ino, Ino),
        path: &str,
        claims: &mut Claims,
        report: &mut Report,
        repairs: bool,
    ) -> Result<bool> {
        let mut node = self.node(ino)?;
        let (count, is_whole) = self.claim(node.chain, claims)?;
        if count == 0 {
            report.add(format!("{path}: a directory without contents; removed"));
            return Ok(false);
        }
        let is_exfat = self.format.kind == Kind::ExFat;
        if !is_exfat && !self.has_dots(&node.chain)? {
            report.add(format!("{path}: not a directory; removed"));
            // Its clusters are free, if nothing else has them.
            let runs = self.runs_from(node.chain, count)?;
            runs.into_iter().for_each(|run| claims.remove(run));
            return Ok(false);
        }
        if !is_whole {
            report.add(format!("{path}: its end is missing"));
            if repairs {
                self.cut_node(&mut node.chain, count)?;
            }
        }
        let bytes = u64::from(count) * u64::from(self.start.cluster_bytes);
        let is_right = !is_exfat || (node.size == bytes && node.written == bytes);
        if is_exfat && !is_right {
            report.add(format!("{path}: has a wrong size"));
        }
        if repairs && (!is_whole || !is_right) {
            node.size = if is_exfat { bytes } else { 0 };
            node.written = node.size;
            self.put_node(ino, &node)?;
        }
        if !is_exfat && self.above_of(&node.chain)? != self.first_cluster(above)? {
            report.add(format!("{path}: is wrong about the directory above it"));
            if repairs {
                self.put_above(&node, above)?;
            }
        }
        Ok(true)
    }

    fn check_file(
        &mut self,
        ino: Ino,
        path: &str,
        claims: &mut Claims,
        report: &mut Report,
        repairs: bool,
    ) -> Result<()> {
        let mut node = self.node(ino)?;
        let (count, _) = self.claim(node.chain, claims)?;
        let cluster = u64::from(self.start.cluster_bytes);
        let needed = node.size.div_ceil(cluster);
        let mut has_changed = false;
        if needed > count.into() {
            report.add(format!(
                "{path}: {} bytes are missing at its end",
                node.size - u64::from(count) * cluster
            ));
            node.size = u64::from(count) * cluster;
            node.written = node.written.min(node.size);
            has_changed = true;
        }
        let kept = needed.min(count.into()) as u32;
        let is_whole = kept == count;
        if !is_whole {
            report.add(format!("{path}: has more clusters than its size needs"));
        }
        // What the chain has after its right part goes away in any case.
        let is_first_wrong = count == 0 && node.chain.first != 0;
        if has_changed || !is_whole || is_first_wrong {
            let runs = self.runs_from(node.chain, count)?;
            let mut skip = kept;
            for run in runs {
                let part = skip.min(run.count);
                skip -= part;
                claims.remove(Run {
                    first: run.first + part,
                    count: run.count - part,
                });
            }
            if repairs {
                self.cut_node(&mut node.chain, kept)?;
                self.put_node(ino, &node)?;
            }
        }
        Ok(())
    }

    /// The first clusters of a chain that is right that far.
    fn runs_from(&mut self, chain: Chain, count: u32) -> Result<Vec<Run>> {
        let clusters = self.clusters.get_mut();
        let mut runs = Vec::new();
        let mut index = 0;
        while index < count {
            let run = clusters.find(&self.store, chain, index, 1)?;
            let run = run.ok_or(Error::Damaged)?;
            index += run.count;
            runs.push(run);
        }
        Ok(runs)
    }

    /// Leaves a chain only what is right. What came after that is free later, if nothing else has
    /// it.
    fn cut_node(&mut self, chain: &mut Chain, count: u32) -> Result<()> {
        match (count, &mut chain.fixed) {
            (0, _) => *chain = Chain::EMPTY,
            (_, Some(fixed)) => *fixed = count,
            (_, None) => self.end_chain(*chain, count)?,
        }
        Ok(())
    }

    fn drop_name(&mut self, directory: Ino, name: &str) -> Result<()> {
        if let Some((item, ino)) = self.item(directory, name)? {
            self.erase(directory, &item)?;
            self.positions.get_mut().forget(ino);
        }
        Ok(())
    }

    /// Compares what is in use with what files have.
    fn check_free(&mut self, claims: &Claims, report: &mut Report, repairs: bool) -> Result<()> {
        let end = self.start.count + FIRST;
        let (mut lost, mut missing) = (0u64, 0u64);
        let mut cluster = FIRST;
        while cluster < end {
            let is_used = self.clusters.get_mut().is_used(cluster);
            let is_claimed = claims.has(cluster);
            report.used += u64::from(is_claimed);
            if is_used == is_claimed {
                cluster += 1;
                continue;
            }
            // Those with the same problem are repaired together.
            let clusters = self.clusters.get_mut();
            let most = end.min(cluster + 4096);
            let count = (cluster..most)
                .take_while(|it| clusters.is_used(*it) == is_used && claims.has(*it) == is_claimed)
                .count() as u32;
            let run = Run {
                first: cluster,
                count,
            };
            let kind = self.format.kind;
            // The table has a note for clusters that the disk cannot keep.
            let is_bad = kind != Kind::ExFat && count_bad(self, run)? == count;
            if is_used && !is_bad {
                lost += u64::from(count);
            } else if !is_used {
                missing += u64::from(count);
                report.used += u64::from(count) - 1;
            }
            if repairs && !is_bad {
                let clusters = self.clusters.get_mut();
                clusters.set_used(&mut self.store, run, is_claimed)?;
                self.save_much(repairs)?;
            }
            cluster += count;
        }
        if lost > 0 {
            report.add(format!("{lost} clusters belong to nothing"));
        }
        if missing > 0 {
            report.add(format!("{missing} clusters of files are said to be free"));
        }
        Ok(())
    }
}

/// How many of some clusters are said to be broken.
fn count_bad<D: Disk, P: Page>(volume: &mut Volume<D, P>, run: Run) -> Result<u32> {
    volume.clusters.get_mut().count_bad(&volume.store, run)
}
