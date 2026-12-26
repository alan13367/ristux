//! The thread that compares the list with what is here.

use super::*;

/// The thread that compares.
pub struct Generator<'a> {
    pub base: &'a Receiver<'a>,
    pub filter: Filter,
    pub names: HashSet<&'a [u8]>,
    /// Nothing in this directory can be made.
    pub skipped: Option<Vec<u8>>,
    /// Directories that are only writable for now, and their permissions.
    pub opened: Vec<(Vec<u8>, u32)>,
    pub is_warned: bool,
}

impl Generator<'_> {
    fn can_delete(&mut self) -> bool {
        if !report::has(report::GENERAL) || self.base.options.ignore_errors {
            return true;
        }
        if !std::mem::replace(&mut self.is_warned, true) {
            report::info("IO error encountered -- skipping file deletion\n");
        }
        false
    }

    /// What is in a directory here, the last one of the order first.
    fn children(&self, dir: &[u8]) -> Vec<Entry> {
        let place = join(&self.base.dest, dir);
        let place = if place.is_empty() {
            b".".to_vec()
        } else {
            place
        };
        let mut found = Vec::new();
        for child in fs::read_dir(path(&place)).into_iter().flatten().flatten() {
            let Ok(info) = fs::symlink_metadata(child.path()) else {
                continue;
            };
            let name = child.file_name().into_vec();
            found.push(Entry {
                name: if dir == b"." { name } else { join(dir, &name) },
                mode: info.mode(),
                device: (info.dev() as u32, 0),
                ..Entry::default()
            });
        }
        found.sort_by(|one, other| other.order(one));
        found
    }

    fn is_protected(&mut self, entry: &Entry) -> bool {
        let dest = &self.base.dest;
        self.filter
            .excludes(&|name| join(dest, name), &entry.name, entry.is_dir())
    }

    /// Removes what the other side does not have in a directory.
    fn delete_in(&mut self, dir: &Entry) {
        if !self.can_delete() {
            return;
        }
        for entry in self.children(&dir.name) {
            if self.names.contains(&entry.name[..]) || self.is_protected(&entry) {
                continue;
            }
            self.delete(&entry);
        }
    }

    /// Removes something with everything in it. Gives whether it is gone.
    fn delete(&mut self, entry: &Entry) -> bool {
        let base = self.base;
        let file = join(&base.dest, &entry.name);
        if entry.is_dir() {
            let above = status(split(&file).0).map(|info| info.dev() as u32);
            if base.options.one_volume && above.is_some_and(|above| above != entry.device.0) {
                report::info(format!(
                    "cannot delete mount point: {}\n",
                    report::name(&entry.name)
                ));
                return false;
            }
            let was = std::mem::replace(&mut self.filter.skips_perishable, true);
            let mut is_empty = true;
            for child in self.children(&entry.name) {
                is_empty &= !self.is_protected(&child) && self.delete(&child);
            }
            self.filter.skips_perishable = was;
            if !is_empty {
                report::info(format!(
                    "cannot delete non-empty directory: {}\n",
                    report::name(&entry.name)
                ));
                return false;
            }
        }
        let count: u64 = log().stats.deleted.iter().map(crate::log::get).sum();
        if base.options.max_delete.is_some_and(|most| count >= most) {
            base.skipped_deletions.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if !base.options.is_dry {
            let result = match entry.is_dir() {
                true => fs::remove_dir(path(&file)),
                false => {
                    let suffix = base.options.suffix.as_deref().unwrap_or_default();
                    let is_backup = base.options.backup_dir.is_none()
                        && !suffix.is_empty()
                        && file.ends_with(suffix);
                    if !is_backup && base.back_up(&file, false) {
                        Ok(())
                    } else {
                        fs::remove_file(path(&file))
                    }
                }
            };
            if let Err(err) = result {
                report::failed(
                    if entry.is_dir() {
                        "delete_file: rmdir"
                    } else {
                        "delete_file: unlink"
                    },
                    &file,
                    &err,
                );
                return false;
            }
        }
        let mut name = report::shown(&entry.name);
        if entry.is_dir() {
            name.push(b'/');
        }
        deleted(&name);
        true
    }

    /// Removes something of another kind, for a new file with this name.
    fn make_room(&mut self, index: usize, info: &Metadata) -> bool {
        let base = self.base;
        let file = base.path(index);
        let entry = &base.list.entries[index];
        if !info.is_dir() {
            if base.options.is_dry || base.back_up(&file, false) {
                return true;
            }
            return fs::remove_file(path(&file))
                .inspect_err(|err| report::failed("unlink", &file, err))
                .is_ok();
        }
        let has_content = fs::read_dir(path(&file)).is_ok_and(|mut dir| dir.next().is_some());
        if has_content && !base.options.force && base.options.delete == Delete::No {
            report::error(&format!(
                "could not make way for new {}: {}",
                if entry.is_link() {
                    "symlink"
                } else {
                    "regular file"
                },
                report::name(&entry.name)
            ));
            report::info(format!(
                "cannot delete non-empty directory: {}\n",
                report::name(&entry.name)
            ));
            return false;
        }
        self.delete(&Entry {
            name: entry.name.clone(),
            mode: DIR,
            device: (info.dev() as u32, 0),
            ..Entry::default()
        })
    }

    fn directory(&mut self, index: usize) -> io::Result<()> {
        let base = self.base;
        let entry = &base.list.entries[index];
        let file = base.path(index);
        let mut old = status(&file);
        if let Some(info) = old.as_ref().filter(|info| !info.is_dir()) {
            let target = fs::metadata(path(&file)).ok().filter(Metadata::is_dir);
            if (base.options.keep_dirlinks || entry.name == b".") && target.is_some() {
                old = target;
            } else if self.make_room(index, info) {
                old = None;
            } else {
                self.skipped = Some(entry.name.clone());
                return Ok(());
            }
        }
        if old.is_none() && base.options.existing {
            self.skipped = Some(entry.name.clone());
            return Ok(());
        }
        let is_new = old.is_none() || entry.name == b"." && base.is_new;
        let elsewhere = is_new
            .then(|| self.basis(entry, |_, info| info.is_dir()))
            .flatten()
            .map(|(_, info)| info);
        let known = old.as_ref().filter(|_| !is_new);
        base.note(
            index,
            known.or(elsewhere.as_ref()),
            if is_new { item::LOCAL } else { 0 },
            None,
        )?;
        if base.options.is_dry {
            if old.is_some() && base.options.delete == Delete::During && entry.has_content {
                self.delete_in(entry);
            }
            return Ok(());
        }
        if old.is_none() {
            let made = match fs::create_dir(path(&file)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir_all(path(&file))
                }
                made => made,
            };
            if let Err(err) = made {
                report::failed("recv_generator: mkdir", &file, &err);
                report::warning("*** Skipping any contents from this failed directory ***");
                self.skipped = Some(entry.name.clone());
                return Ok(());
            }
        }
        let mode = base.mode(entry, known);
        let writable = if base.is_root { mode } else { mode | 0o700 };
        base.dress(&file, entry, writable, is_new);
        if writable != mode {
            self.opened.push((file, mode));
        }
        if base.options.delete == Delete::During && entry.has_content {
            self.delete_in(entry);
        }
        Ok(())
    }

    /// Something that fits, in one of the other directories that the options name.
    fn basis(
        &self,
        entry: &Entry,
        fits: impl Fn(&[u8], &Metadata) -> bool,
    ) -> Option<(Vec<u8>, Metadata)> {
        self.base.options.basis_dirs.iter().find_map(|dir| {
            let file = join(&self.base.beside(dir), &entry.name);
            let info = status(&file)?;
            fits(&file, &info).then_some((file, info))
        })
    }

    /// Makes links, devices, and so on, which need no contents.
    fn special(&mut self, index: usize, old: Option<Metadata>) -> io::Result<()> {
        let base = self.base;
        let entry = &base.list.entries[index];
        let file = base.path(index);
        let fits = |file: &[u8], old: &Metadata| {
            old.mode() & FORMAT == entry.mode & FORMAT
                && match entry.is_link() {
                    true => fs::read_link(path(file))
                        .is_ok_and(|link| link.as_os_str().as_bytes() == entry.link),
                    false => !entry.is_device() || device_of(old) == entry.device,
                }
        };
        let is_same = old.as_ref().is_some_and(|old| fits(&file, old));
        let mut is_silent = false;
        if old.is_none()
            && let Some((found, info)) = self.basis(entry, fits)
        {
            let is_done = match base.options.basis {
                _ if base.differences(entry, Some(&info), 0) != 0 => false,
                Some(Basis::Compare) => true,
                Some(Basis::Link) => {
                    base.options.is_dry || fs::hard_link(path(&found), path(&file)).is_ok()
                }
                _ => {
                    is_silent = true;
                    false
                }
            };
            if is_done {
                return base.say_done(index);
            }
        }
        if let Some(old) = old.as_ref().filter(|_| is_same) {
            base.say_same(index, old, 0)?;
            base.dress(&file, entry, base.mode(entry, Some(old)), false);
            return base.say_done(index);
        }
        let mut known = old;
        if let Some(info) =
            known.take_if(|info| info.is_dir() || info.file_type().is_symlink() != entry.is_link())
            && !self.make_room(index, &info)
        {
            return Ok(());
        }
        let flags = self
            .base
            .differences(entry, known.as_ref(), item::LOCAL | item::SUM);
        if !base.options.is_dry {
            let (dir, name) = split(&file);
            if base.options.relative {
                let _ = fs::create_dir_all(path(dir));
            }
            let temporary = temporary(dir, name);
            let made = match entry.is_link() {
                true => std::os::unix::fs::symlink(path(&entry.link), path(&temporary)),
                false => make_node(&temporary, entry.mode & FORMAT | 0o600, entry.device),
            };
            if let Err(err) = made {
                let what = if entry.is_link() { "symlink" } else { "mknod" };
                report::failed(what, &file, &err);
                return Ok(());
            }
            base.dress(&temporary, entry, base.mode(entry, known.as_ref()), true);
            base.back_up(&file, false);
            if let Err(err) = fs::rename(path(&temporary), path(&file)) {
                report::failed("rename", &file, &err);
                let _ = fs::remove_file(path(&temporary));
                return Ok(());
            }
        }
        if !is_silent {
            let item = Item {
                index,
                flags,
                basis: OWN_FILE,
                name: None,
            };
            item.write(&mut locked(&base.out))?;
        }
        base.say_done(index)
    }

    /// Whether a file is as in the list, without looking at its permissions.
    fn is_same(&self, file: &[u8], info: &Metadata, entry: &Entry) -> bool {
        let options = self.base.options;
        if info.len() != entry.size {
            return false;
        }
        if options.checksum {
            return sum_of(file).is_ok_and(|sum| Some(sum) == entry.sum);
        }
        options.size_only || !options.ignore_times && self.base.is_same_time(info, entry)
    }

    /// Looks for a file in the other directories that the options name. Gives what helps to make
    /// the new one, unless it is made already.
    fn look_elsewhere(
        &mut self,
        index: usize,
    ) -> io::Result<Result<(), Option<(Vec<u8>, u8, Metadata)>>> {
        let base = self.base;
        let options = base.options;
        let entry = &base.list.entries[index];
        let mut best: Option<(u8, Vec<u8>, u8, Metadata)> = None;
        for (number, dir) in options.basis_dirs.iter().enumerate().take(0x80) {
            let file = join(&base.beside(dir), &entry.name);
            let Some(info) = status(&file).filter(Metadata::is_file) else {
                continue;
            };
            let level = match () {
                () if !self.is_same(&file, &info, entry) => 1,
                () if base.differences(entry, Some(&info), 0) & !item::TIME != 0 => 2,
                () => 3,
            };
            if best.as_ref().is_none_or(|best| level > best.0) {
                best = Some((level, file, number as u8, info));
            }
        }
        let Some((level, found, number, info)) = best else {
            return Ok(Err(None));
        };
        if level < 2 {
            return Ok(Err(Some((found, number, info))));
        }
        if level == 3 && options.basis == Some(Basis::Compare) {
            return Ok(Ok(()));
        }
        let file = base.path(index);
        if level == 3 && options.basis == Some(Basis::Link) {
            let linked = options.is_dry || fs::hard_link(path(&found), path(&file)).is_ok();
            if linked {
                base.note(
                    index,
                    Some(&info),
                    item::LOCAL | item::HAS_NAME,
                    Some(Vec::new()),
                )?;
                base.say_done(index)?;
                return Ok(Ok(()));
            }
        }
        if !options.is_dry {
            let (dir, name) = split(&file);
            let temporary = temporary(dir, name);
            if let Err(err) = copy_file(&found, &temporary, &info) {
                report::failed("copy_file", &found, &err);
                let _ = fs::remove_file(path(&temporary));
                return Ok(Err(Some((found, number, info))));
            }
            base.dress(&temporary, entry, base.mode(entry, None), true);
            if let Err(err) = fs::rename(path(&temporary), path(&file)) {
                report::failed("rename", &file, &err);
                return Ok(Ok(()));
            }
        }
        base.note(index, Some(&info), item::LOCAL, None)?;
        base.say_done(index)?;
        Ok(Ok(()))
    }

    fn file(&mut self, index: usize, mut old: Option<Metadata>, is_again: bool) -> io::Result<()> {
        let base = self.base;
        let options = base.options;
        let entry = &base.list.entries[index];
        let file = base.path(index);
        let is_wrong_size = options.max_size.is_some_and(|most| entry.size > most)
            || options.min_size.is_some_and(|least| entry.size < least);
        if is_wrong_size {
            return Ok(());
        }
        if let Some(info) = old.take_if(|info| !info.is_file())
            && !self.make_room(index, &info)
        {
            return Ok(());
        }
        if options.update && !is_again {
            let is_newer = |info: &Metadata| {
                info.mtime() > entry.time.saturating_add(options.modify_window.max(0))
            };
            if old.as_ref().is_some_and(is_newer) {
                if options.verbose > 1 {
                    report::info(format!("{} is newer\n", report::name(&entry.name)));
                }
                return Ok(());
            }
        }
        let mut known = old.clone();
        let mut basis = old.as_ref().map(|_| (file.clone(), OWN_FILE));
        if old.is_none() && !options.basis_dirs.is_empty() && !is_again {
            match self.look_elsewhere(index)? {
                Ok(()) => return Ok(()),
                Err(Some((file, number, info))) => {
                    (basis, known) = (Some((file, number)), Some(info))
                }
                Err(None) => {}
            }
        }
        if let Some(info) = &old {
            if !is_again && self.is_same(&file, info, entry) {
                base.say_same(index, info, 0)?;
                base.dress(&file, entry, base.mode(entry, Some(info)), false);
                return base.say_done(index);
            }
            // Only what is missing at the end comes.
            if options.append && !is_again && info.len() >= entry.size {
                return Ok(());
            }
        }
        let partial = base.partial_path(&file);
        if let Some(partial) = partial
            .filter(|partial| !options.is_dry && status(partial).is_some_and(|info| info.is_file()))
        {
            basis = Some((partial, PARTIAL_FILE));
        }
        if options.is_dry {
            basis = basis.filter(|(_, kind)| *kind == OWN_FILE);
        } else if options.relative {
            let _ = fs::create_dir_all(path(split(&file).0));
        }
        let kind = basis.as_ref().map_or(OWN_FILE, |(_, kind)| *kind);
        let mut flags = item::TRANSFER;
        if options.checksum {
            flags |= item::SUM;
        }
        if kind != OWN_FILE {
            flags |= item::HAS_BASIS;
        }
        let item = Item {
            index,
            flags: base.differences(entry, known.as_ref(), flags),
            basis: kind,
            name: None,
        };
        // The file could not be read. Then all of it comes.
        let source = basis
            .as_ref()
            .filter(|_| !base.whole_file)
            .and_then(|(file, _)| File::open(path(file)).ok());
        if !options.is_dry {
            let asked = Asked {
                basis: source.as_ref().and(basis.map(|(file, _)| file)),
                kind,
            };
            locked(&base.asked).insert(index, asked);
            if options.inplace && options.backup && old.is_some() {
                base.back_up(&file, true);
            }
        }
        item.write(&mut locked(&base.out))?;
        if options.is_dry {
            return Ok(());
        }
        let Some(mut source) = source else {
            return Shape::default().write(&mut locked(&base.out));
        };
        let len = source.metadata()?.len();
        let shape = Shape::of(len, options.block, is_again);
        shape.write(&mut locked(&base.out))?;
        if options.append && !is_again {
            return Ok(());
        }
        // The other side counts on all of them now, whatever happens to the file.
        const AT_ONCE: usize = 64;
        let mut data = vec![0; shape.block as usize];
        let mut sums = Vec::new();
        let mut is_broken = false;
        for number in 0..shape.count as usize {
            let block = &mut data[..shape.len_of(number)];
            is_broken = is_broken || source.read_exact(block).is_err();
            if is_broken {
                block.fill(0);
            }
            sums.extend(Rolling::of(block).value().to_le_bytes());
            sums.extend(&base.session.seed.sum(block)[..shape.strong as usize]);
            if (number + 1) % AT_ONCE == 0 {
                locked(&base.out).put(&sums)?;
                sums.clear();
            }
        }
        locked(&base.out).put(&sums)
    }

    fn entry(&mut self, index: usize) -> io::Result<()> {
        let base = self.base;
        let options = base.options;
        let entry = &base.list.entries[index];
        if let Some(skipped) = &self.skipped {
            let inside = entry.name.strip_prefix(&skipped[..]);
            if skipped == b"." || inside.is_some_and(|rest| rest.starts_with(b"/")) {
                return Ok(());
            }
            self.skipped = None;
        }
        if entry.is_dir() {
            return self.directory(index);
        }
        // Other names of a file come when that one is there.
        if options.hard_links && entry.first.is_some_and(|first| first != index) {
            return Ok(());
        }
        let file = base.path(index);
        let old = status(&file);
        if entry.mode == 0 {
            if let Some(info) = old {
                self.delete(&Entry {
                    name: entry.name.clone(),
                    mode: info.mode(),
                    ..Entry::default()
                });
            }
            return Ok(());
        }
        if old.is_none() && options.existing {
            return Ok(());
        }
        if old.is_some() && options.ignore_existing {
            if options.verbose > 1 {
                report::info(format!("{} exists\n", report::name(&entry.name)));
            }
            return Ok(());
        }
        let is_allowed = match () {
            () if entry.is_file() => return self.file(index, old, false),
            () if entry.is_link() => options.links,
            () if entry.is_device() => options.devices && base.is_root,
            () => options.specials,
        };
        if !is_allowed {
            report::info(format!(
                "skipping non-regular file \"{}\"\n",
                report::name(&entry.name)
            ));
            return Ok(());
        }
        if entry.is_link() && options.safe_links && is_unsafe(&entry.link, &entry.name) {
            if options.verbose > 0 {
                let (name, link) = (report::name(&entry.name), report::name(&entry.link));
                report::info(format!(
                    "ignoring unsafe symlink \"{name}\" -> \"{link}\"\n"
                ));
            }
            return Ok(());
        }
        self.special(index, old)
    }

    /// Gives files their other names.
    fn link_files(&mut self) -> io::Result<()> {
        let base = self.base;
        for (index, entry) in base.list.entries.iter().enumerate() {
            let Some(first) = entry
                .first
                .filter(|first| *first != index && entry.is_active)
            else {
                continue;
            };
            let (source, file) = (base.path(first), base.path(index));
            let (there, mut old) = (status(&source), status(&file));
            if there.is_none() && !base.options.is_dry || old.is_none() && base.options.existing {
                continue;
            }
            let is_one = there
                .as_ref()
                .zip(old.as_ref())
                .is_some_and(|(one, other)| (one.dev(), one.ino()) == (other.dev(), other.ino()));
            if let Some(info) = old.as_ref().filter(|_| is_one) {
                base.say_same(index, info, item::LOCAL | item::HAS_NAME)?;
                continue;
            }
            if let Some(info) = old.take_if(|info| info.is_dir())
                && !self.make_room(index, &info)
            {
                continue;
            }
            if !base.options.is_dry {
                let (dir, name) = split(&file);
                let temporary = temporary(dir, name);
                base.back_up(&file, false);
                let linked = fs::hard_link(path(&source), path(&temporary));
                if let Err(err) = linked.and_then(|()| fs::rename(path(&temporary), path(&file))) {
                    report::failed("link", &file, &err);
                    let _ = fs::remove_file(path(&temporary));
                    continue;
                }
            }
            let name = base.list.entries[first].name.clone();
            base.note(
                index,
                old.as_ref(),
                item::LOCAL | item::HAS_NAME,
                Some(name),
            )?;
            base.say_done(index)?;
        }
        Ok(())
    }

    fn delete_all(&mut self) {
        for entry in self
            .base
            .list
            .entries
            .iter()
            .filter(|entry| entry.is_active && entry.has_content)
        {
            let is_there =
                status(&join(&self.base.dest, &entry.name)).is_some_and(|info| info.is_dir());
            if is_there || entry.name == b"." {
                self.delete_in(entry);
            }
        }
    }

    pub fn run(&mut self, news: &mpsc::Receiver<News>) -> io::Result<()> {
        let base = self.base;
        let options = base.options;
        let end_part = || {
            let mut out = locked(&base.out);
            out.index(DONE)?;
            out.flush()
        };
        // Files that came wrong, until the other thread has seen the end of a part.
        let wait = || {
            let mut again = Vec::new();
            loop {
                match news.recv() {
                    Ok(News::Again(index)) => again.push(index),
                    Ok(News::Part) => return Ok(again),
                    Err(_) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                }
            }
        };
        if options.delete == Delete::Before {
            self.delete_all();
        }
        for (index, entry) in base.list.entries.iter().enumerate() {
            if entry.is_active && !options.list_only {
                self.entry(index)?;
            }
        }
        end_part()?;
        for index in wait()? {
            let old = status(&base.path(index));
            self.file(index, old, true)?;
        }
        end_part()?;
        wait()?;
        for (index, partial) in locked(&base.delayed).drain(..) {
            let file = base.path(index);
            base.back_up(&file, false);
            if let Err(err) = fs::rename(path(&partial), path(&file)) {
                report::failed("rename", &file, &err);
            }
            let _ = fs::remove_dir(path(split(&partial).0));
            base.say_done(index)?;
        }
        if options.hard_links && !options.list_only {
            self.link_files()?;
        }
        end_part()?;
        wait()?;
        if options.delete == Delete::After {
            self.delete_all();
        }
        if !options.is_dry {
            for entry in base
                .list
                .entries
                .iter()
                .rev()
                .filter(|entry| entry.is_active && entry.is_dir())
            {
                let file = join(&base.dest, &entry.name);
                let file = if base.is_single {
                    base.dest.clone()
                } else if file.is_empty() {
                    b".".to_vec()
                } else {
                    file
                };
                let old = fs::metadata(path(&file))
                    .ok()
                    .filter(|_| base.keeps_time(entry));
                if old.is_some_and(|old| !base.is_same_time(&old, entry)) {
                    base.put_time(&file, entry);
                }
            }
            for (file, mode) in self.opened.drain(..).rev() {
                let _ = set_mode(&file, mode);
            }
        }
        let skipped = base.skipped_deletions.load(Ordering::Relaxed);
        if skipped > 0 {
            report::note(report::LIMIT);
            report::warning(&format!(
                "Deletions stopped due to --max-delete limit ({skipped} skipped)"
            ));
        }
        if base.session.is_server && options.stats && options.delete != Delete::No {
            let counts = std::array::from_fn(|kind| crate::log::get(&log().stats.deleted[kind]));
            write_deletions(&mut locked(&base.out), counts)?;
        }
        end_part()?;
        wait()?;
        end_part()
    }
}
