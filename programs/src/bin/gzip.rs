//! Packs and unpacks files. The name that it is called by says which format is meant.

use std::{
    env,
    fs::{self, File, Permissions},
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt},
    },
    process::ExitCode,
    time::{Duration, UNIX_EPOCH},
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    pack::{self, Format, Original, Packer},
    path,
};

const HELP: &str = "\
Usage: gzip [OPTION]... [FILE]...
Pack files, and put .gz after their names. Without FILE, or for `-`, pack the
standard input. These names are for other formats, or for unpacking:

  gzip, bzip2, xz           pack
  gunzip, bunzip2, unxz     unpack, the same as with -d
  zcat, bzcat, xzcat        unpack to the standard output, the same as with -dc

  -c, --stdout, --to-stdout  write to the standard output, and keep the files
  -d, --decompress          unpack
  -f, --force               replace files that exist, and allow links
  -k, --keep                keep the files
  -l, --list                show how much smaller the files are
  -n, --no-name             do not keep the name and the time (gzip)
  -N, --name                use the name and the time that were kept (gzip)
  -q, --quiet               no warnings
  -r, --recursive           also files in directories (gzip)
  -S, --suffix=SUFFIX       use SUFFIX in place of .gz
  -t, --test                check whether packed files are fine
  -v, --verbose             say what is done
  -z, --compress            pack
  -0 ... -9, --fast, --best  from fast to small
  -T, --threads=NUM         accepted; one is used
";

const KNOWN: Known = Known {
    short: "0123456789acdefhklnNqrS:tT:vVzLM:sC:",
    long: &[
        ("stdout", 'c'),
        ("to-stdout", 'c'),
        ("decompress", 'd'),
        ("uncompress", 'd'),
        ("force", 'f'),
        ("keep", 'k'),
        ("list", 'l'),
        ("no-name", 'n'),
        ("name", 'N'),
        ("quiet", 'q'),
        ("recursive", 'r'),
        ("suffix=", 'S'),
        ("test", 't'),
        ("verbose", 'v'),
        ("compress", 'z'),
        ("fast", '1'),
        ("best", '9'),
        ("extreme", 'e'),
        ("threads=", 'T'),
        ("memlimit=", 'M'),
        ("check=", 'C'),
        ("rsyncable", 'a'),
        ("synchronous", 'a'),
        ("small", 's'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Pack,
    Unpack,
    Test,
    List,
}

struct Program {
    name: String,
    format: Format,
    action: Action,
    level: u32,
    to_output: bool,
    is_forced: bool,
    keeps: bool,
    is_quiet: bool,
    is_recursive: bool,
    is_verbose: bool,
    /// Whether to keep or use the original name, if somebody has said so.
    with_name: Option<bool>,
    suffix: Option<Vec<u8>>,
    /// 2 after warnings, and 1 after errors.
    status: u8,
    /// Sums of what `-l` shows.
    total: (u64, u64, u32),
    /// What the header of the last listed file took.
    overhead: u64,
}

/// What a file was packed with, if it was with `gzip`.
#[derive(Default)]
struct Header {
    name: Option<Vec<u8>>,
    time: u32,
}

fn header(start: &[u8]) -> Header {
    let mut header = Header::default();
    if start.len() < 10 {
        return header;
    }
    header.time = u32::from_le_bytes([start[4], start[5], start[6], start[7]]);
    let flags = start[3];
    let mut rest = &start[10..];
    if flags & 4 != 0 && rest.len() >= 2 {
        let len = usize::from(rest[0]) + usize::from(rest[1]) * 256;
        rest = rest.get(2 + len..).unwrap_or_default();
    }
    if flags & 8 != 0 {
        let name: Vec<u8> = rest.iter().copied().take_while(|byte| *byte != 0).collect();
        // Only the last part, or it could lead anywhere.
        let name = name
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or_default()
            .to_vec();
        header.name = Some(name).filter(|name| !name.is_empty() && name != b"." && name != b"..");
    }
    header
}

/// How many bytes `gzip` needs for itself, which its ratios leave out.
fn overhead(start: &[u8]) -> u64 {
    if start.len() < 18 || !start.starts_with(&[0x1f, 0x8b]) {
        return 0;
    }
    let flags = start[3];
    let mut len = 10;
    if flags & 4 != 0 {
        len += 2 + usize::from(start[10]) + usize::from(start[11]) * 256;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            let rest = start.get(len..).unwrap_or_default();
            len += 1 + rest.iter().position(|byte| *byte == 0).unwrap_or(0);
        }
    }
    len += if flags & 2 != 0 { 2 } else { 0 };
    // The checksum and the size follow after the data.
    len as u64 + 8
}

fn file_overhead(name: &std::path::Path) -> u64 {
    let mut start = Vec::new();
    let read = File::open(name).and_then(|file| file.take(1 << 12).read_to_end(&mut start));
    read.map_or(0, |_| overhead(&start))
}

/// Counts what goes through.
struct Counter<T>(T, u64);

impl<T: Read> Read for Counter<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let len = self.0.read(buffer)?;
        self.1 += len as u64;
        Ok(len)
    }
}

impl<T: Write> Write for Counter<T> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let len = self.0.write(data)?;
        self.1 += len as u64;
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

fn main() -> ExitCode {
    end_with_reader();
    let name = env::args_os().next().unwrap_or_default();
    let name = String::from_utf8_lossy(
        name.as_bytes()
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or_default(),
    )
    .into_owned();
    let format = match name.as_str() {
        "bzip2" | "bunzip2" | "bzcat" => Format::Bzip2,
        "xz" | "unxz" | "xzcat" => Format::Xz,
        _ => Format::Gzip,
    };
    let unpacks = matches!(name.as_str(), "gunzip" | "bunzip2" | "unxz") || name.ends_with("cat");
    let mut program = Program {
        to_output: name.ends_with("cat"),
        // Messages come from the program for the format, whatever name was used.
        name: match format {
            Format::Gzip => String::from("gzip"),
            _ => name,
        },
        format,
        action: if unpacks {
            Action::Unpack
        } else {
            Action::Pack
        },
        level: if format == Format::Bzip2 { 9 } else { 6 },
        is_forced: false,
        keeps: false,
        is_quiet: false,
        is_recursive: false,
        is_verbose: false,
        with_name: None,
        suffix: None,
        status: 0,
        total: (0, 0, 0),
        overhead: 0,
    };
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprintln!(
                "{0}: {message}\nTry `{0} --help' for more information.",
                program.name
            );
            return ExitCode::from(1);
        }
    };
    for (letter, value) in found.options {
        match letter {
            '0'..='9' => program.level = letter as u32 - '0' as u32,
            'c' => program.to_output = true,
            'd' => program.action = Action::Unpack,
            'z' => program.action = Action::Pack,
            't' => program.action = Action::Test,
            'l' => program.action = Action::List,
            'f' => program.is_forced = true,
            'k' => program.keeps = true,
            'n' => program.with_name = Some(false),
            'N' => program.with_name = Some(true),
            'q' => program.is_quiet = true,
            'r' => program.is_recursive = true,
            'S' => program.suffix = value,
            'v' => program.is_verbose = true,
            'h' => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            'V' | 'L' => {
                println!("{} (ristux) {}", program.name, env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }
    if found.rest.is_empty() {
        program.input();
    }
    for name in &found.rest {
        match name.as_slice() {
            b"-" => program.input(),
            name => program.file(name),
        }
    }
    if program.action == Action::List && program.total.2 > 1 {
        let (packed, size, _) = program.total;
        program.line(packed, size, program.overhead, "(totals)");
    }
    ExitCode::from(program.status)
}

impl Program {
    fn warn(&mut self, message: &str) {
        if !self.is_quiet {
            eprintln!("{}: {message}", self.name);
        }
        if self.status == 0 {
            self.status = 2;
        }
    }

    fn fail(&mut self, message: &str) {
        eprintln!("{}: {message}", self.name);
        self.status = 1;
    }

    fn suffix(&self) -> Vec<u8> {
        let usual = match self.format {
            Format::Bzip2 => ".bz2",
            Format::Xz => ".xz",
            _ => ".gz",
        };
        self.suffix.clone().unwrap_or_else(|| usual.into())
    }

    /// The name of a file without the ending of a format.
    fn unpacked_name(&self, name: &[u8]) -> Option<Vec<u8>> {
        let suffix = self.suffix();
        if let Some(start) = name
            .strip_suffix(suffix.as_slice())
            .filter(|start| !start.is_empty() && !start.ends_with(b"/"))
        {
            return Some(start.to_vec());
        }
        let others: &[(&str, &str)] = match self.format {
            Format::Bzip2 => &[(".tbz2", ".tar"), (".tbz", ".tar"), (".bz", "")],
            Format::Xz => &[(".txz", ".tar"), (".lzma", "")],
            _ => &[
                (".tgz", ".tar"),
                (".taz", ".tar"),
                ("-gz", ""),
                (".z", ""),
                (".Z", ""),
                ("_z", ""),
            ],
        };
        others.iter().find_map(|(end, new)| {
            let start = name
                .strip_suffix(end.as_bytes())
                .filter(|start| !start.is_empty())?;
            Some([start, new.as_bytes()].concat())
        })
    }

    fn problem(&self, err: &io::Error) -> String {
        match err.kind() {
            io::ErrorKind::UnexpectedEof => String::from("unexpected end of file"),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput | io::ErrorKind::Other => {
                format!("invalid compressed data ({err})")
            }
            _ => describe(err),
        }
    }

    /// Moves the data. Gives the sizes of both sides.
    fn convert(
        &self,
        input: impl Read,
        original: Original,
        out: impl Write,
    ) -> Result<(u64, u64), String> {
        let mut input = BufReader::with_capacity(1 << 16, Counter(input, 0));
        let mut out = Counter(io::BufWriter::with_capacity(1 << 16, out), 0);
        let problem = |err: io::Error| self.problem(&err);
        if self.action == Action::Pack {
            let mut packer =
                Packer::new(Some(self.format), self.level, original, &mut out).map_err(problem)?;
            io::copy(&mut input, &mut packer).map_err(problem)?;
            packer.finish().map_err(problem)?;
        } else {
            let start = input.fill_buf().map_err(problem)?;
            let format = pack::detect(start);
            // `zcat` with files that are not packed shows them if it is forced to.
            if format.is_none() && self.is_forced && self.to_output {
                io::copy(&mut input, &mut out).map_err(problem)?;
            } else {
                let is_right = match self.format {
                    Format::Gzip => format.is_some(),
                    wanted => format == Some(wanted),
                };
                let Some(format) = format.filter(|_| is_right) else {
                    return Err(match (start.len(), self.format) {
                        (0..2, _) => String::from("unexpected end of file"),
                        (_, Format::Gzip) => String::from("not in gzip format"),
                        (_, Format::Bzip2) => String::from("is not a bzip2 file"),
                        _ => String::from("File format not recognized"),
                    });
                };
                let mut unpacked = pack::unpack(format, &mut input).map_err(problem)?;
                io::copy(&mut unpacked, &mut out).map_err(problem)?;
            }
        }
        out.flush().map_err(problem)?;
        Ok((input.get_ref().1, out.1))
    }

    fn input(&mut self) {
        let input = io::stdin().lock();
        if self.action == Action::List {
            return self.list(input, "stdout");
        }
        let is_terminal = match self.action {
            Action::Pack => io::stdout().is_terminal(),
            _ => io::stdin().is_terminal(),
        };
        if is_terminal && !self.is_forced {
            let what = if self.action == Action::Pack {
                "written to"
            } else {
                "read from"
            };
            return self.fail(&format!(
                "compressed data not {what} a terminal. Use -f to force it."
            ));
        }
        let result = match self.action {
            Action::Test => self.convert(input, Original::default(), io::sink()),
            _ => self.convert(input, Original::default(), io::stdout().lock()),
        };
        if let Err(message) = result {
            self.fail(&format!("stdin: {message}"));
        }
    }

    fn file(&mut self, name: &[u8]) {
        let shown = String::from_utf8_lossy(name).into_owned();
        let mut name = name.to_vec();
        let mut meta = fs::symlink_metadata(path(&name));
        if self.action != Action::Pack
            && meta
                .as_ref()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            // The ending can be left out.
            let longer = [name.as_slice(), &self.suffix()].concat();
            if let Ok(found) = fs::symlink_metadata(path(&longer)) {
                (name, meta) = (longer, Ok(found));
            }
        }
        let is_packed = self.action == Action::Pack || self.unpacked_name(&name).is_some();
        let shown = match meta.is_ok() || is_packed {
            true => String::from_utf8_lossy(&name).into_owned(),
            false => shown + &String::from_utf8_lossy(&self.suffix()),
        };
        let changes = matches!(self.action, Action::Pack | Action::Unpack) && !self.to_output;
        let meta = match meta {
            Ok(meta) if meta.is_symlink() && (!changes || self.is_forced) => {
                fs::metadata(path(&name))
            }
            meta => meta,
        };
        let meta = match meta {
            Ok(meta) => meta,
            Err(err) => return self.fail(&format!("{shown}: {}", describe(&err))),
        };
        if meta.is_dir() {
            if !self.is_recursive {
                return self.warn(&format!("{shown} is a directory -- ignored"));
            }
            let names = fs::read_dir(path(&name)).map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            });
            match names {
                Ok(mut names) => {
                    names.sort();
                    for name in names {
                        self.file(name.as_os_str().as_bytes());
                    }
                }
                Err(err) => self.fail(&format!("{shown}: {}", describe(&err))),
            }
            return;
        }
        if !meta.is_file() && changes {
            return self.warn(&format!(
                "{shown} is not a directory or a regular file - ignored"
            ));
        }
        if self.action == Action::Pack
            && self.unpacked_name(&name).is_some()
            && !self.to_output
            && !self.is_forced
        {
            let suffix = String::from_utf8_lossy(&self.suffix()).into_owned();
            return self.warn(&format!("{shown} already has {suffix} suffix -- unchanged"));
        }
        let mut file = match File::open(path(&name)) {
            Ok(file) => file,
            Err(err) => return self.fail(&format!("{shown}: {}", describe(&err))),
        };
        if self.action == Action::List {
            return self.list(file, &shown);
        }
        let own = name
            .rsplit(|byte| *byte == b'/')
            .next()
            .unwrap_or_default()
            .to_vec();
        let original = match self.with_name {
            Some(false) => Original::default(),
            _ => Original {
                name: own,
                time: u32::try_from(meta.mtime()).unwrap_or(0),
            },
        };
        if !changes {
            let result = match self.action {
                Action::Test => self.convert(file, original, io::sink()),
                _ => self.convert(file, original, io::stdout().lock()),
            };
            match result {
                Ok(_) if self.is_verbose && self.action == Action::Test => {
                    eprintln!("{shown}:\t OK")
                }
                Ok((from, to)) if self.is_verbose => {
                    eprintln!(
                        "{shown}:\t{}",
                        self.ratio(from, to, file_overhead(&path(&name)))
                    )
                }
                Ok(_) => {}
                Err(message) => self.fail(&format!("{shown}: {message}")),
            }
            return;
        }
        let mut time = meta.mtime();
        let target = if self.action == Action::Pack {
            [name.as_slice(), &self.suffix()].concat()
        } else {
            let Some(mut target) = self.unpacked_name(&name) else {
                return self.warn(&format!("{shown}: unknown suffix -- ignored"));
            };
            if self.with_name == Some(true) && self.format == Format::Gzip {
                let mut start = vec![0; 4096];
                let len = file.read(&mut start).unwrap_or(0);
                let _ = io::Seek::rewind(&mut file);
                let header = header(&start[..len]);
                if let Some(old) = header.name {
                    let directory = name.len()
                        - name
                            .rsplit(|byte| *byte == b'/')
                            .next()
                            .map_or(0, <[u8]>::len);
                    target = [&name[..directory], &old].concat();
                }
                if header.time != 0 {
                    time = i64::from(header.time);
                }
            }
            target
        };
        let shown_target = String::from_utf8_lossy(&target).into_owned();
        if fs::symlink_metadata(path(&target)).is_ok() {
            if !self.is_forced && !self.may_replace(&shown_target) {
                return self.warn_exists(&shown_target);
            }
            if let Err(err) = fs::remove_file(path(&target)) {
                return self.fail(&format!("{shown_target}: {}", describe(&err)));
            }
        }
        let new = match File::options()
            .write(true)
            .create_new(true)
            .open(path(&target))
        {
            Ok(new) => new,
            Err(err) => return self.fail(&format!("{shown_target}: {}", describe(&err))),
        };
        // Nobody else may read it before it is complete.
        let _ = new.set_permissions(Permissions::from_mode(0o600));
        let result = self.convert(file, original, &new).and_then(|sizes| {
            // Only root can give files away, so an error does not matter.
            let _ = std::os::unix::fs::fchown(&new, Some(meta.uid()), Some(meta.gid()));
            let time = UNIX_EPOCH + Duration::from_secs(time.max(0) as u64);
            new.set_permissions(Permissions::from_mode(meta.mode() & 0o7777))
                .and_then(|()| new.set_modified(time))
                .map_err(|err| describe(&err))?;
            Ok(sizes)
        });
        match result {
            Err(message) => {
                let _ = fs::remove_file(path(&target));
                self.fail(&format!("{shown}: {message}"));
            }
            Ok((from, to)) => {
                if self.is_verbose {
                    let verb = if self.keeps {
                        "created"
                    } else {
                        "replaced with"
                    };
                    eprintln!(
                        "{shown}:\t{} -- {verb} {shown_target}",
                        self.ratio(
                            from,
                            to,
                            file_overhead(&path(match self.action {
                                Action::Pack => &target,
                                _ => &name,
                            }))
                        )
                    );
                }
                if !self.keeps
                    && let Err(err) = fs::remove_file(path(&name))
                {
                    self.fail(&format!("{shown}: {}", describe(&err)));
                }
            }
        }
    }

    /// Asks at the terminal whether a file may be replaced.
    fn may_replace(&self, name: &str) -> bool {
        if !io::stdin().is_terminal() {
            return false;
        }
        eprint!(
            "{}: {name} already exists; do you wish to overwrite (y or n)? ",
            self.name
        );
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).is_ok() && answer.trim_start().starts_with(['y', 'Y'])
    }

    fn warn_exists(&mut self, name: &str) {
        match self.format {
            Format::Gzip => self.warn(&format!("{name} already exists;\tnot overwritten")),
            _ => self.fail(&format!("{name}: File exists")),
        }
    }

    /// How much smaller the packed side is.
    fn ratio(&self, from: u64, to: u64, overhead: u64) -> String {
        let (packed, size) = if self.action == Action::Pack {
            (to, from)
        } else {
            (from, to)
        };
        let saved = if size == 0 {
            0.0
        } else {
            100.0 - 100.0 * packed.saturating_sub(overhead) as f64 / size as f64
        };
        format!("{saved:5.1}%")
    }

    fn line(&self, packed: u64, size: u64, overhead: u64, name: &str) {
        println!(
            "{packed:>19} {size:>19} {} {name}",
            self.ratio(packed, size, overhead)
        );
    }

    fn list(&mut self, mut input: impl Read, name: &str) {
        let mut start = Vec::new();
        let read = input.by_ref().take(1 << 12).read_to_end(&mut start);
        if let Err(err) = read {
            return self.fail(&format!("{name}: {}", describe(&err)));
        }
        self.overhead = overhead(&start);
        let input = start.chain(input);
        let action = std::mem::replace(&mut self.action, Action::Test);
        let result = self.convert(input, Original::default(), io::sink());
        self.action = action;
        let (packed, size) = match result {
            Ok(sizes) => sizes,
            Err(message) => return self.fail(&format!("{name}: {message}")),
        };
        if self.total.2 == 0 && !self.is_quiet {
            println!("         compressed        uncompressed  ratio uncompressed_name");
        }
        self.total = (self.total.0 + packed, self.total.1 + size, self.total.2 + 1);
        let bytes = name.as_bytes();
        let unpacked = self.unpacked_name(bytes).unwrap_or_else(|| bytes.to_vec());
        self.line(
            packed,
            size,
            self.overhead,
            &String::from_utf8_lossy(&unpacked),
        );
    }
}
