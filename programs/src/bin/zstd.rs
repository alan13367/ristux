//! `zstd`, with the names `unzstd`, `zstdcat`, and `zstdmt`.

use std::{
    env,
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, BufRead, BufReader, BufWriter, IsTerminal, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::ExitCode,
};

use ristux_programs::{
    args, describe, end_with_reader,
    pack::{
        self, Format,
        zstd::{ZstdWriter, next_frame},
    },
};

const HELP: &str = "\
Usage: zstd [OPTIONS...] [INPUT... | -] [-o OUTPUT]
Pack files, and put .zst after their names. Without INPUT, or for `-`, pack the standard input.
The files stay. As unzstd it unpacks, and as zstdcat it unpacks to the standard output.

  -o OUTPUT                 write to this file
  -k, --keep                keep the files (as always)
  --rm                      remove them when all is fine
  -#                        from 1, which is fast, to 19, which is small [3]
  --ultra, --fast[=#]       up to 22, and the fastest
  -d, --decompress          unpack, also files of gzip and xz
  -t, --test                check packed files
  -l, --list                show what is in packed files
  -f, --force               replace files, and pass through what is not packed with -dc
  -c, --stdout              write to the standard output
  -r                        also files in directories
  --filelist LIST           read names from a file
  --output-dir-flat DIR     put the results into this directory
  --exclude-compressed      leave out what is packed already
  -T#, --threads=#          use so many threads, or all processors with 0
  -q, --quiet               say less, and nothing with -qq
  -v, --verbose             say more
  -V, --version             show the version

Dictionaries (-D, --train) and --patch-from do not exist here.
";

const ENDINGS: [(&str, &str); 6] = [
    (".zst", ""),
    (".tzst", ".tar"),
    (".gz", ""),
    (".tgz", ".tar"),
    (".xz", ""),
    (".txz", ".tar"),
];

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Pack,
    Unpack,
    Test,
    List,
}

struct Program {
    action: Action,
    level: u32,
    threads: Option<usize>,
    to_output: bool,
    is_forced: bool,
    removes: bool,
    is_recursive: bool,
    skips_packed: bool,
    directory: Option<PathBuf>,
    output: Option<PathBuf>,
    /// 2 as usual, less with `-q`, and more with `-v`.
    loudness: i32,
    /// How many files there were, and their sizes before and after.
    done: (u32, u64, u64),
    has_failed: bool,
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
    let name = Path::new(&name)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut program = Program {
        action: if matches!(&*name, "unzstd" | "zstdcat") {
            Action::Unpack
        } else {
            Action::Pack
        },
        level: 3,
        threads: (name != "zstdmt").then_some(1),
        to_output: name == "zstdcat",
        is_forced: name == "zstdcat",
        removes: false,
        is_recursive: false,
        skips_packed: false,
        directory: None,
        output: None,
        loudness: if name == "zstdcat" { 1 } else { 2 },
        done: (0, 0, 0),
        has_failed: false,
    };
    // A name in the environment is weaker than an option.
    let level = env::var("ZSTD_CLEVEL").ok().and_then(|it| it.parse().ok());
    program.level = level.unwrap_or(program.level);
    let names = match program.parse(args::all()) {
        Ok(Some(names)) => names,
        Ok(None) => return ExitCode::SUCCESS,
        Err(message) => {
            eprint!("{message} \n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    program.run(names);
    ExitCode::from(u8::from(program.has_failed))
}

impl Program {
    /// Returns the names of files, or nothing if there is nothing more to do.
    fn parse(&mut self, args: Vec<Vec<u8>>) -> Result<Option<Vec<PathBuf>>, String> {
        let mut names = Vec::new();
        let mut args = args.into_iter();
        let mut only_names = false;
        while let Some(arg) = args.next() {
            if only_names || arg == b"-" || !arg.starts_with(b"-") {
                names.push(PathBuf::from(std::ffi::OsString::from_vec(arg)));
                continue;
            }
            let arg = String::from_utf8_lossy(&arg).into_owned();
            let wrong = || format!("Incorrect parameter: {arg}");
            let Some(long) = arg.strip_prefix("--") else {
                let mut letters = arg[1..].chars().peekable();
                while let Some(letter) = letters.next() {
                    let mut number = |first: Option<char>| {
                        let mut value = first.and_then(|it| it.to_digit(10)).unwrap_or(0);
                        while let Some(digit) = letters.peek().and_then(|it| it.to_digit(10)) {
                            value = value.saturating_mul(10).saturating_add(digit);
                            letters.next();
                        }
                        value
                    };
                    match letter {
                        '0'..='9' => self.level = number(Some(letter)),
                        'T' => self.threads = Some(number(None) as usize).filter(|it| *it > 0),
                        'B' | 'M' => {
                            number(None);
                            // The size can have a unit.
                            letters.by_ref().for_each(drop);
                        }
                        'z' => self.action = Action::Pack,
                        'd' => self.action = Action::Unpack,
                        't' => self.action = Action::Test,
                        'l' => self.action = Action::List,
                        'c' => self.to_output = true,
                        'f' => self.is_forced = true,
                        'k' => self.removes = false,
                        'r' => self.is_recursive = true,
                        'q' => self.loudness -= 1,
                        'v' => self.loudness += 1,
                        'C' | 'n' => {}
                        'o' => {
                            let rest: String = letters.by_ref().collect();
                            let value = match rest.is_empty() {
                                true => args.next(),
                                false => Some(rest.into_bytes()),
                            };
                            let value = value.ok_or("error: missing command argument")?;
                            self.output = Some(OsStr::from_bytes(&value).into());
                        }
                        'h' | 'H' => {
                            print!("{HELP}");
                            return Ok(None);
                        }
                        'V' => {
                            println!("zstd (ristux) {}", env!("CARGO_PKG_VERSION"));
                            return Ok(None);
                        }
                        _ => return Err(wrong()),
                    }
                }
                continue;
            };
            let (word, mut value) = match long.split_once('=') {
                Some((word, value)) => (word, Some(value.to_owned())),
                None => (long, None),
            };
            let mut needed = || {
                let next = || {
                    args.next()
                        .map(|it| String::from_utf8_lossy(&it).into_owned())
                };
                value
                    .take()
                    .or_else(next)
                    .ok_or("error: missing command argument")
            };
            match word {
                "" => only_names = true,
                "compress" => self.action = Action::Pack,
                "decompress" | "uncompress" => self.action = Action::Unpack,
                "test" => self.action = Action::Test,
                "list" => self.action = Action::List,
                "stdout" | "to-stdout" => self.to_output = true,
                "force" => self.is_forced = true,
                "keep" => self.removes = false,
                "rm" => self.removes = true,
                "quiet" => self.loudness -= 1,
                "verbose" => self.loudness += 1,
                "fast" => self.level = 1,
                "best" => self.level = 19,
                "threads" => {
                    let count = needed()?.parse().map_err(|_| wrong())?;
                    self.threads = Some(count).filter(|it| *it > 0);
                }
                "exclude-compressed" => self.skips_packed = true,
                "output-dir-flat" => self.directory = Some(needed()?.into()),
                "filelist" => {
                    let place = needed()?;
                    let text = fs::read(&place);
                    let text = text.map_err(|err| format!("error: {place}: {}", describe(&err)))?;
                    let lines = text.split(|it| *it == b'\n').filter(|it| !it.is_empty());
                    names.extend(lines.map(|it| PathBuf::from(OsStr::from_bytes(it))));
                }
                // They only change how the work is done.
                "ultra"
                | "long"
                | "adapt"
                | "rsyncable"
                | "single-thread"
                | "auto-threads"
                | "progress"
                | "no-progress"
                | "check"
                | "no-check"
                | "asyncio"
                | "no-asyncio"
                | "sparse"
                | "no-sparse"
                | "content-size"
                | "no-content-size"
                | "no-dictID"
                | "stream-size"
                | "size-hint"
                | "target-compressed-block-size"
                | "memory"
                | "memlimit"
                | "compress-literals"
                | "no-compress-literals"
                | "row-match-finder"
                | "no-row-match-finder" => {}
                "format" => {
                    let format = needed()?;
                    if format != "zstd" {
                        return Err(format!("error: use {format} for this format"));
                    }
                }
                "help" => {
                    print!("{HELP}");
                    return Ok(None);
                }
                "version" => {
                    println!("zstd (ristux) {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                _ => return Err(wrong()),
            }
        }
        Ok(Some(names))
    }

    fn fail(&mut self, text: &str) {
        if self.loudness > 0 {
            eprintln!("{text}");
        }
        self.has_failed = true;
    }

    fn say(&self, text: &str) {
        if self.loudness > 1 {
            eprintln!("{text}");
        }
    }

    fn collect(&mut self, name: &Path, found: &mut Vec<PathBuf>) {
        let shown = name.display();
        if name == Path::new("-") {
            return found.push(name.into());
        }
        match fs::metadata(name) {
            Err(err) => {
                let text = format!("zstd: can't stat {shown} : {} -- ignored ", describe(&err));
                self.fail(&text);
            }
            Ok(data) if data.is_dir() && self.is_recursive => {
                let entries = fs::read_dir(name).into_iter().flatten().flatten();
                let mut inside: Vec<PathBuf> = entries.map(|it| it.path()).collect();
                inside.sort();
                for name in inside {
                    self.collect(&name, found);
                }
            }
            Ok(data) if data.is_dir() => {
                self.fail(&format!("zstd: {shown} is a directory -- ignored "));
            }
            Ok(_) => found.push(name.into()),
        }
    }

    fn run(&mut self, names: Vec<PathBuf>) {
        let is_list = self.action == Action::List;
        if is_list {
            println!("Frames  Skips  Compressed  Uncompressed  Ratio  Check  Filename");
        }
        let mut found = Vec::new();
        for name in &names {
            self.collect(name, &mut found);
        }
        if names.is_empty() {
            if is_list {
                self.fail("zstd: --list does not support reading from standard input ");
                return;
            }
            found.push("-".into());
        }
        let is_packed = |name: &PathBuf| {
            let name = name.as_os_str().as_bytes();
            let mut others = [
                ".bz2", ".lz4", ".zip", ".7z", ".rar", ".jpg", ".png", ".mp4",
            ]
            .iter();
            ENDINGS.iter().any(|it| name.ends_with(it.0.as_bytes()))
                || others.any(|it| name.ends_with(it.as_bytes()))
        };
        if self.skips_packed && self.action == Action::Pack {
            found.retain(|name| !is_packed(name));
        }
        if is_list {
            for name in &found {
                self.list(name);
            }
            return;
        }
        let is_single = found.len() == 1;
        // Several files can go into one.
        if let Some(output) = self
            .output
            .clone()
            .filter(|_| !self.to_output && found.len() > 1)
        {
            self.say(&format!(
                "zstd: WARNING: all input files will be processed and concatenated into a single \
                 output file: {} \nThe concatenated output CANNOT regenerate original file names \
                 nor directory structure. ",
                output.display()
            ));
            if self.may_write(&output) {
                match File::create(&output) {
                    Ok(mut file) => found.iter().for_each(|name| {
                        self.convert(name, &mut file, &output, false);
                    }),
                    Err(err) => {
                        self.fail(&format!("zstd: {}: {}", output.display(), describe(&err)));
                    }
                }
            }
        } else {
            for name in &found {
                self.file(name, is_single);
            }
        }
        let (count, before, after) = self.done;
        if count > 1 {
            self.say(&match self.action {
                Action::Pack => format!(
                    "{count:3} files compressed : {:.2}% ({} => {})",
                    percent(before, after),
                    size(before),
                    size(after)
                ),
                _ => format!("{count} files decompressed : {after} bytes total "),
            });
        }
    }

    /// Whether the file does not exist, or can be replaced.
    fn may_write(&mut self, place: &Path) -> bool {
        // Devices such as /dev/null are fine.
        let exists = fs::metadata(place).is_ok_and(|it| it.is_file());
        if self.is_forced || !exists {
            return true;
        }
        let shown = place.display();
        if self.loudness <= 1 {
            self.fail(&format!("zstd: {shown} already exists; not overwritten  "));
            return false;
        }
        eprint!("zstd: {shown} already exists; overwrite (y/n) ? ");
        let mut line = String::new();
        let _ = io::stdin().lock().read_line(&mut line);
        if line.starts_with(['y', 'Y']) {
            return true;
        }
        self.fail("Not overwritten  \n ");
        false
    }

    /// Where the result for a file goes.
    fn target(&mut self, name: &Path) -> Option<PathBuf> {
        let mut target = match self.action {
            Action::Pack => {
                let mut target = name.as_os_str().to_owned();
                target.push(".zst");
                target
            }
            _ => {
                let bytes = name.as_os_str().as_bytes();
                let ending = ENDINGS.iter().find_map(|(end, new)| {
                    let start = bytes
                        .strip_suffix(end.as_bytes())
                        .filter(|it| !it.is_empty())?;
                    Some([start, new.as_bytes()].concat())
                });
                let Some(target) = ending else {
                    self.fail(&format!(
                        "zstd: {}: unknown suffix (.zst/.tzst/.gz/.tgz/.xz/.txz expected). Can't \
                         derive the output file name. Specify it with -o dstFileName. Ignoring.",
                        name.display()
                    ));
                    return None;
                };
                std::ffi::OsString::from_vec(target)
            }
        };
        if let Some(directory) = &self.directory {
            let name = Path::new(&target).file_name().unwrap_or_default();
            target = directory.join(name).into();
        }
        Some(target.into())
    }

    fn file(&mut self, name: &Path, is_single: bool) {
        let is_input = name == Path::new("-");
        if self.action == Action::Test {
            self.convert(name, &mut io::sink(), Path::new(""), is_single);
            return;
        }
        let output = self.output.clone().filter(|_| !self.to_output);
        if self.to_output || (is_input && output.is_none()) {
            if self.action == Action::Pack && io::stdout().is_terminal() && !self.to_output {
                self.fail("zstd: stdout is a console, aborting");
                return;
            }
            // Somebody who reads the result gets no message about it.
            let loudness = self.loudness;
            self.loudness = loudness.min(1);
            self.convert(name, &mut io::stdout().lock(), Path::new(""), false);
            self.loudness = loudness;
            return;
        }
        let Some(target) = output.or_else(|| self.target(name)) else {
            return;
        };
        if !self.may_write(&target) {
            return;
        }
        // Nothing is written to what is no packed file.
        let is_fine = self.action == Action::Pack || is_input || self.check_format(name);
        if !is_fine {
            return;
        }
        let mut file = match File::create(&target) {
            Ok(file) => file,
            Err(err) => {
                self.fail(&format!("zstd: {}: {}", target.display(), describe(&err)));
                return;
            }
        };
        if !self.convert(name, &mut file, &target, is_single) {
            if fs::metadata(&target).is_ok_and(|it| it.is_file()) {
                let _ = fs::remove_file(&target);
            }
            return;
        }
        if is_input {
            return;
        }
        if let Ok(data) = fs::metadata(name) {
            let _ = file.set_permissions(Permissions::from_mode(data.mode() & 0o777));
            if let Ok(time) = data.modified() {
                let _ = file.set_modified(time);
            }
        }
        if self.removes
            && let Err(err) = fs::remove_file(name)
        {
            self.fail(&format!("zstd: {}: {}", name.display(), describe(&err)));
        }
    }

    fn check_format(&mut self, name: &Path) -> bool {
        let mut start = Vec::new();
        let read = File::open(name).and_then(|it| it.take(16).read_to_end(&mut start));
        if read.is_ok() && !is_packed(&start) {
            self.fail(&format!("zstd: {}: unsupported format ", name.display()));
            return false;
        }
        true
    }

    /// Packs or unpacks one file. Returns whether that worked.
    fn convert(
        &mut self,
        name: &Path,
        out: &mut dyn Write,
        target: &Path,
        is_single: bool,
    ) -> bool {
        let is_input = name == Path::new("-");
        let shown = if is_input {
            "/*stdin*\\".into()
        } else {
            name.display().to_string()
        };
        let input: Box<dyn Read> = match is_input {
            true => Box::new(io::stdin().lock()),
            false => match File::open(name) {
                Ok(file) => Box::new(file),
                Err(err) => {
                    self.fail(&format!("zstd: {shown}: {}", describe(&err)));
                    return false;
                }
            },
        };
        let mut out = Counter(BufWriter::with_capacity(1 << 17, out), 0);
        let mut input = BufReader::with_capacity(1 << 17, Counter(input, 0));
        let result = match self.action {
            Action::Pack => {
                let mut packer = ZstdWriter::new(&mut out, self.level, self.threads);
                io::copy(&mut input, &mut packer).and_then(|_| packer.finish().map(drop))
            }
            _ => self.unpack(&mut input, &mut out),
        };
        let result = result.and_then(|()| out.flush());
        let (before, after) = (input.get_ref().1, out.1);
        if let Err(err) = result {
            let text = match err.kind() {
                io::ErrorKind::BrokenPipe => std::process::exit(0),
                io::ErrorKind::Unsupported => format!("zstd: {shown}: unsupported format "),
                io::ErrorKind::UnexpectedEof => {
                    format!("{shown} : Read error (39) : premature end ")
                }
                _ => format!("{shown} : {} ", describe(&err)),
            };
            self.fail(&text);
            return false;
        }
        self.done.0 += 1;
        self.done.1 += before;
        self.done.2 += after;
        if is_single {
            self.say(&match self.action {
                Action::Pack => format!(
                    "{shown:<20} :{:6.2}%   ({} => {}, {}) ",
                    percent(before, after),
                    size(before),
                    size(after),
                    target.display()
                ),
                _ => format!("{shown:<20}: {after} bytes "),
            });
        }
        true
    }

    fn unpack(&self, input: &mut dyn BufRead, out: &mut impl Write) -> io::Result<()> {
        let start = input.fill_buf()?;
        let passes = self.is_forced && self.to_output;
        if start.is_empty() && !passes {
            // An empty file is no packed one.
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if !is_packed(start) {
            if passes {
                return io::copy(input, out).map(drop);
            }
            return Err(io::ErrorKind::Unsupported.into());
        }
        // Another file can follow, and then something that is none.
        let format = pack::detect(start).unwrap_or(Format::Zstd);
        let mut unpacked = pack::unpack(format, input)?;
        io::copy(&mut unpacked, out).map(drop)
    }

    fn list(&mut self, name: &Path) {
        let shown = name.display();
        let (mut frames, mut skipped, mut packed, mut unpacked) = (0, 0, 0, Some(0));
        let mut has_checksum = false;
        let result = File::open(name).and_then(|file| {
            let mut input = BufReader::new(file);
            while let Some((frame, len)) = next_frame(&mut input)? {
                packed += len;
                if frame.is_skipped {
                    skipped += 1;
                    continue;
                }
                frames += 1;
                has_checksum = frame.has_checksum;
                unpacked = unpacked.zip(frame.size).map(|(sum, size)| sum + size);
            }
            Ok(())
        });
        match result {
            Err(err) if err.kind() == io::ErrorKind::InvalidData || frames == 0 => {
                self.fail(&format!("File \"{shown}\" not compressed by zstd "));
                return;
            }
            Err(err) => {
                self.fail(&format!("zstd: {shown}: {}", describe(&err)));
                return;
            }
            Ok(()) => {}
        }
        let check = if has_checksum { "XXH64" } else { "None" };
        let (whole, ratio) = match unpacked {
            Some(size_) => (
                size(size_),
                format!("{:.3}", size_ as f64 / packed.max(1) as f64),
            ),
            None => (String::new(), String::new()),
        };
        println!(
            "{:6}  {skipped:5}  {:>10}  {whole:>12}  {ratio:>5}  {check:>5}  {shown}",
            frames + skipped,
            size(packed)
        );
    }
}

fn is_packed(start: &[u8]) -> bool {
    // Parts that a reader leaves out can come first.
    pack::detect(start).is_some_and(|it| it != Format::Bzip2)
        || (start.len() >= 4 && start[0] & 0xf0 == 0x50 && start[1..4] == [0x2a, 0x4d, 0x18])
}

fn percent(before: u64, after: u64) -> f64 {
    if before == 0 {
        0.0
    } else {
        after as f64 / before as f64 * 100.0
    }
}

/// A size with three digits and a unit, such as `3.93 KiB`.
fn size(bytes: u64) -> String {
    let units = [
        (1u64 << 40, "TiB"),
        (1 << 30, "GiB"),
        (1 << 20, "MiB"),
        (1 << 10, "KiB"),
    ];
    let Some((unit, name)) = units.into_iter().find(|it| bytes >= it.0) else {
        return format!("{bytes:6} B");
    };
    let value = bytes as f64 / unit as f64;
    let digits = match value {
        ..10.0 => 2,
        ..100.0 => 1,
        _ => 0,
    };
    format!("{value:6.digits$} {name}")
}
