//! Commands for packed files: `zgrep`, `zdiff`, `zless`, and those with similar names.

use std::{
    env,
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::AsRawFd,
    process::{Child, Command, Stdio},
    thread,
};

use ristux_programs::{args, describe, pack, path};

use crate::{Outcome, shown};

/// What the messages of these commands begin with.
fn packer() -> &'static str {
    let name = env::args().next().unwrap_or_default();
    match name.rsplit('/').next().unwrap_or_default() {
        name if name.starts_with("bz") => "bzip2",
        name if name.starts_with("xz") => "xz",
        name if name.starts_with("zstd") => "zstd",
        _ => "gzip",
    }
}

fn called() -> String {
    let name = env::args().next().unwrap_or_default();
    name.rsplit('/').next().unwrap_or_default().to_owned()
}

fn open(name: &[u8]) -> io::Result<Box<dyn Read + Send>> {
    Ok(match name {
        b"-" => Box::new(io::stdin()),
        name => Box::new(File::open(path(name))?),
    })
}

/// Gives a command a file as its input, unpacked, and waits for the end. Returns its status, and
/// whether the file was fine.
fn feed(mut command: Command, name: &[u8]) -> Result<(u8, bool), (u8, String)> {
    let program = command.get_program().to_string_lossy().into_owned();
    let failed = |err: io::Error| (2, format!("{program}: {}", describe(&err)));
    let input = match open(name) {
        Ok(input) => input,
        Err(err) => {
            eprintln!("{}: {}: {}", packer(), shown(name), describe(&err));
            return Ok((1, false));
        }
    };
    let mut child = command.stdin(Stdio::piped()).spawn().map_err(failed)?;
    let is_fine = pour(input, child.stdin.take(), name);
    let status = child.wait().map_err(failed)?;
    Ok((status.code().map_or(2, |it| it as u8), is_fine))
}

fn pour(input: impl Read, out: Option<impl Write>, name: &[u8]) -> bool {
    let Some(mut out) = out else {
        return false;
    };
    let result = pack::unpack_any(input).and_then(|mut input| io::copy(&mut input, &mut out));
    match result {
        Err(err) if err.kind() != io::ErrorKind::BrokenPipe => {
            eprintln!("{}: {}: {}", packer(), shown(name), describe(&err));
            false
        }
        _ => true,
    }
}

const GREP_HELP: &str = "\
Usage: zgrep [OPTION]... [-e] PATTERN [FILE]...
Look for PATTERN in files that can be packed with gzip, bzip2, xz, or zstd. The options are those
of `grep`, without -r. `zegrep` and `zfgrep` stand for -E and -F.
";

pub fn grep() -> Outcome {
    let name = called();
    let mut options: Vec<Vec<u8>> = Vec::new();
    let mut files = Vec::new();
    let mut has_pattern = false;
    let mut with_name = None;
    let mut only_files = false;
    let mut args = args::all().into_iter();
    while let Some(arg) = args.next() {
        if only_files || !arg.starts_with(b"-") || arg == b"-" {
            files.push(arg);
            continue;
        }
        if arg == b"--" {
            only_files = true;
            continue;
        }
        if let Some(long) = arg.strip_prefix(b"--") {
            let long = shown(long);
            let word = long.split('=').next().unwrap_or_default().to_owned();
            match word.as_str() {
                "help" => {
                    print!("{GREP_HELP}");
                    return Ok(0);
                }
                "version" => {
                    println!("{name} (ristux) {}", env!("CARGO_PKG_VERSION"));
                    return Ok(0);
                }
                "recursive"
                | "dereference-recursive"
                | "directories"
                | "null-data"
                | "include"
                | "exclude"
                | "exclude-dir" => {
                    return Err((2, format!("--{word}: option not supported")));
                }
                "with-filename" => with_name = Some(true),
                "no-filename" => with_name = Some(false),
                "regexp" | "file" => has_pattern = true,
                _ => {}
            }
            let has_value = [
                "regexp",
                "file",
                "max-count",
                "after-context",
                "before-context",
            ];
            let needs = has_value.contains(&&*word) || word == "context" || word == "label";
            options.push(arg.clone());
            if needs && !long.contains('=') {
                options.extend(args.next());
            }
            continue;
        }
        for (at, letter) in arg.iter().enumerate().skip(1) {
            match letter {
                b'r' | b'R' | b'd' | b'D' | b'Z' => {
                    let text = format!("-{}: option not supported", char::from(*letter));
                    return Err((2, text));
                }
                b'H' => with_name = Some(true),
                b'h' => with_name = Some(false),
                b'e' | b'f' | b'm' | b'A' | b'B' | b'C' => {
                    has_pattern |= matches!(letter, b'e' | b'f');
                    let mut option = vec![b'-', *letter];
                    match arg.get(at + 1..).filter(|it| !it.is_empty()) {
                        Some(rest) => option.extend_from_slice(rest),
                        None => {
                            options.push(option);
                            option = args.next().ok_or_else(|| {
                                (2, format!("-{}: missing value", char::from(*letter)))
                            })?;
                        }
                    }
                    options.push(option);
                    break;
                }
                letter => options.push(vec![b'-', *letter]),
            }
        }
    }
    if !has_pattern {
        if files.is_empty() {
            return Err((2, format!("missing pattern; try `{name} --help' for help")));
        }
        options.push(b"-e".to_vec());
        options.push(files.remove(0));
    }
    let with_name = with_name.unwrap_or(files.len() > 1);
    if files.is_empty() {
        files.push(b"-".to_vec());
    }
    let mut status = 1;
    let mut has_failed = false;
    for file in &files {
        let mut command = Command::new("grep");
        match () {
            () if name.contains("egrep") => drop(command.arg("-E")),
            () if name.contains("fgrep") => drop(command.arg("-F")),
            () => {}
        }
        command.args(options.iter().map(|it| path(it)));
        if with_name {
            command.arg("-H");
        }
        if file != b"-" {
            command.arg("--label").arg(path(file));
        }
        let (found, is_fine) = feed(command, file)?;
        has_failed |= !is_fine || found > 1;
        status = status.min(found);
    }
    Ok(if has_failed { 2 } else { status })
}

/// Whether a file is packed.
fn is_packed(name: &[u8]) -> bool {
    let start = File::open(path(name)).and_then(|file| {
        let mut input = BufReader::new(file);
        Ok(pack::detect(input.fill_buf()?).is_some())
    });
    name == b"-" || start.unwrap_or(false)
}

pub fn diff() -> Outcome {
    let name = called();
    let program = if name.ends_with("cmp") { "cmp" } else { "diff" };
    let (mut options, mut files) = (Vec::new(), Vec::new());
    for arg in args::all() {
        match arg.as_slice() {
            b"--help" => {
                println!(
                    "Usage: {name} [OPTION]... FILE1 [FILE2]\n\
                     Compare files that can be packed, with the options of `{program}`. Without \
                     FILE2, compare\nFILE1 with the file of the same name without its ending."
                );
                return Ok(0);
            }
            b"-" => files.push(arg),
            arg if arg.starts_with(b"-") => options.push(arg.to_vec()),
            _ => files.push(arg),
        }
    }
    let usage = || {
        (
            2,
            String::from("invalid number of operands; try `--help' for help"),
        )
    };
    let (first, second) = match files.as_slice() {
        [first] => {
            let endings = [".gz", ".bz2", ".xz", ".zst", ".z", ".Z"];
            let base = endings
                .iter()
                .find_map(|it| first.strip_suffix(it.as_bytes()));
            (first.clone(), base.ok_or_else(usage)?.to_vec())
        }
        [first, second] => (first.clone(), second.clone()),
        _ => return Err(usage()),
    };
    let failed = |err: io::Error| (2, format!("{program}: {}", describe(&err)));
    for name in [&first, &second].into_iter().filter(|it| **it != b"-") {
        if let Err(err) = File::open(path(name)) {
            eprintln!("{}: {}: {}", packer(), shown(name), describe(&err));
            return Ok(2);
        }
    }
    let mut command = Command::new(program);
    command.args(options.iter().map(|it| path(it)));
    match (is_packed(&first), is_packed(&second)) {
        (true, true) => {
            // The second one comes through a pipe with a name.
            let (reader, writer) = io::pipe().map_err(failed)?;
            let number = reader.as_raw_fd();
            // SAFETY: Only the flag that closes it in other programs is taken away.
            if unsafe { libc::fcntl(number, libc::F_SETFD, 0) } != 0 {
                return Err(failed(io::Error::last_os_error()));
            }
            command.arg("-").arg(format!("/dev/fd/{number}"));
            let input = open(&second).map_err(failed)?;
            let child = command.stdin(Stdio::piped()).spawn().map_err(failed)?;
            drop(reader);
            let work = thread::spawn(move || pour(input, Some(writer), &second));
            finish(child, &first, failed, || work.join().unwrap_or(false))
        }
        (true, false) => {
            command.arg("-").arg(path(&second));
            let child = command.stdin(Stdio::piped()).spawn().map_err(failed)?;
            finish(child, &first, failed, || true)
        }
        (false, true) => {
            command.arg(path(&first)).arg("-");
            let child = command.stdin(Stdio::piped()).spawn().map_err(failed)?;
            finish(child, &second, failed, || true)
        }
        (false, false) => {
            command.arg(path(&first)).arg(path(&second));
            let status = command.status().map_err(failed)?;
            Ok(status.code().map_or(2, |it| it as u8))
        }
    }
}

fn finish(
    mut child: Child,
    name: &[u8],
    failed: impl Fn(io::Error) -> (u8, String),
    other: impl FnOnce() -> bool,
) -> Outcome {
    let input = open(name).map_err(&failed)?;
    let is_fine = pour(input, child.stdin.take(), name);
    let status = child.wait().map_err(failed)?;
    let is_fine = other() && is_fine;
    Ok(if is_fine {
        status.code().map_or(2, |it| it as u8)
    } else {
        2
    })
}

pub fn less() -> Outcome {
    let (mut options, mut files) = (Vec::new(), Vec::new());
    for arg in args::all() {
        match arg.as_slice() {
            b"--help" => {
                println!(
                    "Usage: {} [OPTION]... [FILE]...\n\
                     Show files that can be packed, with the options of `less`.",
                    called()
                );
                return Ok(0);
            }
            arg if arg.len() > 1 && b"-+".contains(&arg[0]) => options.push(arg.to_vec()),
            _ => files.push(arg),
        }
    }
    if files.is_empty() {
        files.push(b"-".to_vec());
    }
    let mut worst = 0;
    for file in &files {
        let mut command = Command::new("less");
        command.args(options.iter().map(|it| path(it)));
        let (status, is_fine) = feed(command, file)?;
        worst = worst.max(if is_fine { status } else { 1 });
    }
    Ok(worst)
}
