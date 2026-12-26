//! The thread that writes the contents that come.

use super::*;

/// The thread that writes.
pub struct Writer<'a> {
    pub base: &'a Receiver<'a>,
    pub reader: Reader,
    pub part: u32,
}

/// Where the contents go. Without a file, they only have to be read.
struct Target {
    file: Option<File>,
    at: u64,
    /// Whether zeros are left out.
    is_sparse: bool,
    has_hole: bool,
}

impl Target {
    fn put(&mut self, data: &[u8]) -> io::Result<()> {
        self.at += data.len() as u64;
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        if self.is_sparse {
            for part in data.chunks(4096) {
                self.has_hole = part.iter().all(|byte| *byte == 0);
                if self.has_hole {
                    file.seek(SeekFrom::Current(part.len() as i64))?;
                } else {
                    file.write_all(part)?;
                }
            }
            return Ok(());
        }
        file.write_all(data)
    }
}

impl Writer<'_> {
    /// Reads the contents of a file. Gives whether they are what the other side sent.
    fn contents(
        &mut self,
        input: &mut In,
        shape: &Shape,
        basis: Option<&File>,
        target: &mut Target,
        index: usize,
        in_place: bool,
        appends: bool,
    ) -> io::Result<bool> {
        let options = self.base.options;
        let size = self.base.list.entries[index].size;
        let mut basis = basis;
        let mut progress = Progress::new(index);
        // Nothing can happen to a whole file inside of this process.
        let has_sum = !self.base.session.is_local || shape.count > 0;
        let mut sum = Md5::new();
        // An error here must not end everything, because the rest of the file still comes.
        let mut trouble: Option<io::Error> = None;
        let mut data = Vec::new();
        if appends {
            let old = shape.total();
            if options.append_verify
                && let Some(mut file) = basis
            {
                let mut part = vec![0; 256 << 10];
                let mut left = old;
                while left > 0 {
                    let len = part.len().min(left as usize);
                    if let Err(err) = file.read_exact(&mut part[..len]) {
                        trouble = Some(err);
                        break;
                    }
                    sum.add(&part[..len]);
                    left -= len as u64;
                }
            }
            if let Some(file) = &mut target.file {
                file.seek(SeekFrom::Start(old))?;
            }
            target.at = old;
        }
        let (mut literal, mut matched) = (0, 0);
        loop {
            match self.reader.next(input)? {
                Token::End => break,
                Token::Data(part) => {
                    literal += part.len() as u64;
                    if has_sum {
                        sum.add(&part);
                    }
                    if let Err(err) = target.put(&part) {
                        trouble.get_or_insert(err);
                        target.file = None;
                    }
                }
                Token::Block(number) => {
                    if number >= shape.count as usize {
                        return Err(wrong("a block that does not exist"));
                    }
                    let len = shape.len_of(number);
                    let start = number as u64 * shape.block as u64;
                    matched += len as u64;
                    data.resize(len, 0);
                    let read = match &mut basis {
                        Some(file) => file
                            .seek(SeekFrom::Start(start))
                            .and_then(|_| file.read_exact(&mut data)),
                        None => Err(io::ErrorKind::NotFound.into()),
                    };
                    if let Err(err) = read {
                        trouble.get_or_insert(err);
                        data.fill(0);
                    }
                    sum.add(&data);
                    self.reader.saw(&data)?;
                    let is_there = in_place && start == target.at;
                    let put = match &mut target.file {
                        Some(file) if is_there => {
                            target.at += len as u64;
                            file.seek(SeekFrom::Start(target.at)).map(drop)
                        }
                        _ => target.put(&data),
                    };
                    if let Err(err) = put {
                        trouble.get_or_insert(err);
                        target.file = None;
                    }
                }
            }
            log().progress(target.at.min(size), size, &mut progress);
        }
        let is_right = input.exact(16)? == sum.end() || !has_sum;
        if size == 0 || target.at != size {
            log().progress(size, size, &mut progress);
        }
        let stats = &log().stats;
        for (counter, count) in [
            (&stats.literal, literal),
            (&stats.matched, matched),
            (&stats.transferred, 1),
            (&stats.transferred_size, size),
        ] {
            add(counter, count);
        }
        if let Some(file) = &mut target.file
            && (in_place || target.has_hole)
            && let Err(err) = file.set_len(target.at)
        {
            trouble.get_or_insert(err);
        }
        match trouble {
            Some(err) => Err(io::Error::other(Trouble(err))),
            None => Ok(is_right),
        }
    }

    fn file(&mut self, input: &mut In, item: &Item, news: &mpsc::Sender<News>) -> io::Result<()> {
        let base = self.base;
        let options = base.options;
        let index = item.index;
        let entry = &base.list.entries[index];
        let shape = Shape::read(input)?;
        // Only what this side asked for may come.
        let asked = locked(&base.asked).remove(&index);
        let asked = asked.ok_or_else(|| wrong("a file came that nobody asked for"))?;
        let file = base.path(index);
        let shows_first = options.progress;
        if shows_first {
            log().item(entry, &base.dest, item.flags, None);
        }
        let old = status(&file);
        let basis = asked
            .basis
            .as_ref()
            .and_then(|basis| File::open(path(basis)).ok());
        let in_place = options.inplace;
        let appends = options.append && self.part == 0;
        let (dir, name) = split(&file);
        let written = match (&options.temp_dir, in_place) {
            (_, true) => file.clone(),
            (Some(dir), _) => temporary(&base.beside(dir), name),
            _ => temporary(dir, name),
        };
        let mut how = File::options();
        how.write(true).mode(0o600);
        let made = if in_place {
            how.create(true).open(path(&written))
        } else {
            how.create_new(true).open(path(&written))
        };
        let partial = base.partial_path(&file);
        // A partial file replaces the old one, unless there is a directory for it.
        let keep = options
            .partial
            .then(|| partial.clone().unwrap_or_else(|| file.clone()));
        let mut target = Target {
            file: None,
            at: 0,
            is_sparse: options.sparse && !in_place,
            has_hole: false,
        };
        match made {
            Ok(made) => {
                target.file = Some(made);
                if !in_place {
                    *locked(&OPEN) = Some(Open {
                        temporary: written.clone(),
                        keep,
                    });
                }
            }
            Err(err) => report::failed(if in_place { "open" } else { "mkstemp" }, &written, &err),
        }
        let is_made = target.file.is_some();
        let own = in_place && asked.kind == OWN_FILE;
        let result = self.contents(
            input,
            &shape,
            basis.as_ref(),
            &mut target,
            index,
            own,
            appends,
        );
        let is_right = match result {
            Ok(is_right) => is_right,
            Err(err) => {
                let Some(trouble) = err.get_ref().and_then(|err| err.downcast_ref::<Trouble>())
                else {
                    // The connection is gone, and what came may help the next time.
                    give_up();
                    return Err(err);
                };
                report::failed("write", &file, &trouble.0);
                give_up();
                return Ok(());
            }
        };
        if !is_made {
            return Ok(());
        }
        drop(target);
        if !is_right {
            let is_last = self.part > 0;
            if is_last {
                give_up();
            } else {
                *locked(&OPEN) = None;
                if !in_place {
                    let _ = fs::remove_file(path(&written));
                }
            }
            let end = if is_last { "" } else { " (will try again)" };
            let start = if is_last { "ERROR" } else { "WARNING" };
            let text = format!(
                "{start}: {} failed verification -- update discarded{end}.",
                report::name(&entry.name)
            );
            if is_last {
                report::error(&text);
            } else {
                report::warning(&text);
                let _ = news.send(News::Again(index));
            }
            return Ok(());
        }
        base.dress(&written, entry, base.mode(entry, old.as_ref()), true);
        let waits = options.delay_updates && !in_place;
        if !in_place {
            let to = match &partial {
                Some(partial) if waits => {
                    let dir = split(partial).0;
                    let _ = fs::create_dir_all(path(dir));
                    let _ = set_mode(dir, 0o700);
                    partial.clone()
                }
                _ => {
                    base.back_up(&file, false);
                    file.clone()
                }
            };
            let moved = move_file(&written, &to);
            *locked(&OPEN) = None;
            if let Err(err) = moved {
                report::failed("rename", &written, &err);
                let _ = fs::remove_file(path(&written));
                return Ok(());
            }
            if waits {
                locked(&base.delayed).push((index, to));
            }
        }
        if asked.kind == PARTIAL_FILE
            && !waits
            && let Some(partial) = &partial
        {
            let _ = fs::remove_file(path(partial));
            let _ = fs::remove_dir(path(split(partial).0));
        }
        if !shows_first {
            log().item(entry, &base.dest, item.flags, None);
        }
        if waits { Ok(()) } else { base.say_done(index) }
    }

    pub fn run(&mut self, input: &mut In, news: &mpsc::Sender<News>) -> io::Result<()> {
        let base = self.base;
        let count = base.list.entries.len();
        loop {
            let Some(item) = Item::read(input, count, |_| Ok(()))? else {
                self.part += 1;
                let _ = news.send(News::Part);
                if self.part > 2 {
                    break;
                }
                continue;
            };
            if item.flags & item::TRANSFER == 0 || base.options.is_dry {
                let entry = &base.list.entries[item.index];
                log().item(entry, &base.dest, item.flags, item.name.as_deref());
                continue;
            }
            self.file(input, &item, news)?;
        }
        if !base.session.is_server && !base.session.is_local {
            for _ in 0..5 {
                input.long(3)?;
            }
        }
        if Item::read(input, count, |_| Ok(()))?.is_some() {
            return Err(wrong("something came after the end"));
        }
        let _ = news.send(News::Part);
        Ok(())
    }
}

/// An error on this side, while the contents of a file went on.
#[derive(Debug)]
struct Trouble(io::Error);

impl std::fmt::Display for Trouble {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(out)
    }
}

impl std::error::Error for Trouble {}
