//! `sdiff`, which shows two files beside each other, and can merge them by asking.

use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::unix::{ffi::OsStringExt, process::CommandExt},
    process::{Command, ExitCode, Stdio},
};

use ristux_programs::{
    args::{self, Known},
    describe, path,
};

const HELP: &str = "\
Usage: sdiff [OPTION]... FILE1 FILE2
Show the differences between two files beside each other.

  -o, --output=FILE         ask which side to take, and write the result into FILE
  -i, --ignore-case         upper and lower case are the same
  -E, --ignore-tab-expansion, -Z, --ignore-trailing-space, -b, --ignore-space-change,
  -W, --ignore-all-space, -B, --ignore-blank-lines, -I, --ignore-matching-lines=RE
                            what does not count
      --strip-trailing-cr   leave out carriage returns at the ends of lines
  -a, --text                all files are texts
  -w, --width=NUM           use NUM columns (130)
  -l, --left-column         only the left one of lines that are the same
  -s, --suppress-common-lines  no lines that are the same
  -t, --expand-tabs         blanks instead of tabs
      --tabsize=NUM         the distance of tabs (8)
  -d, --minimal             the smallest set of changes

The exit status is 0 if both are the same, 1 if they differ, and 2 for trouble.
";

const COMMANDS: &str = "\
ed:\tEdit then use both versions, each decorated with a header.
eb:\tEdit then use both versions.
el or e1:\tEdit then use the left version.
er or e2:\tEdit then use the right version.
e:\tDiscard both versions then edit a new one.
l or 1:\tUse the left version.
r or 2:\tUse the right version.
s:\tSilently include common lines.
v:\tVerbosely include common lines.
q:\tQuit.
";

const KNOWN: Known = Known {
    short: "abBdEHiI:lo:stvw:WZ",
    long: &[
        ("ignore-case", 'i'),
        ("ignore-blank-lines", 'B'),
        ("ignore-space-change", 'b'),
        ("ignore-all-space", 'W'),
        ("ignore-matching-lines=", 'I'),
        ("ignore-tab-expansion", 'E'),
        ("ignore-trailing-space", 'Z'),
        ("left-column", 'l'),
        ("output=", 'o'),
        ("strip-trailing-cr", '\u{1}'),
        ("suppress-common-lines", 's'),
        ("expand-tabs", 't'),
        ("tabsize=", '\u{2}'),
        ("text", 'a'),
        ("minimal", 'd'),
        ("speed-large-files", 'H'),
        ("width=", 'w'),
        ("diff-program=", '\u{3}'),
        ("help", 'h'),
        ("version", 'v'),
    ],
    stops_early: false,
};

pub fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("sdiff: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8, String> {
    let wrong = |text: String| format!("{text}\nsdiff: Try 'sdiff --help' for more information.");
    let given = args::all();
    let found = KNOWN.parse(given.iter().cloned()).map_err(wrong)?;
    let mut diff = Command::new("diff");
    diff.arg("-y");
    let mut output = None;
    let mut hides_common = false;
    for (letter, value) in found.options {
        let value = OsString::from_vec(value.unwrap_or_default());
        let named = |name: &str| {
            let mut option = OsString::from(name);
            option.push(&value);
            option
        };
        match letter {
            'o' => output = Some(value),
            's' => hides_common = true,
            'w' => drop(diff.arg(named("--width="))),
            'W' => drop(diff.arg("-w")),
            'I' => drop(diff.arg(named("--ignore-matching-lines="))),
            'l' => drop(diff.arg("--left-column")),
            '\u{1}' => drop(diff.arg("--strip-trailing-cr")),
            '\u{2}' => drop(diff.arg(named("--tabsize="))),
            '\u{3}' => {}
            'h' => {
                print!("{HELP}");
                return Ok(0);
            }
            'v' => {
                println!("sdiff (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            other => drop(diff.arg(format!("-{other}"))),
        }
    }
    let [left, right]: [Vec<u8>; 2] = found.rest.try_into().map_err(|rest: Vec<Vec<u8>>| {
        wrong(match rest.get(2) {
            Some(extra) => format!("extra operand '{}'", String::from_utf8_lossy(extra)),
            None => {
                let last = rest.last().cloned().unwrap_or_else(|| b"sdiff".to_vec());
                format!("missing operand after '{}'", String::from_utf8_lossy(&last))
            }
        })
    })?;
    let failed = |err: io::Error| format!("diff: {}", describe(&err));
    let Some(output) = output else {
        if hides_common {
            diff.arg("--suppress-common-lines");
        }
        diff.arg("--").args([path(&left), path(&right)]);
        return Err(failed(diff.exec()));
    };
    if left == b"-" || right == b"-" {
        return Err("cannot interactively merge standard input".into());
    }
    let open = |name: &[u8]| {
        let shown = String::from_utf8_lossy(name).into_owned();
        let file = File::open(path(name)).map_err(|err| format!("{shown}: {}", describe(&err)))?;
        Ok::<_, String>(Lines {
            name: shown,
            input: BufReader::new(file),
            at: 0,
        })
    };
    let (left_file, right_file) = (open(&left)?, open(&right)?);
    let result = File::create(&output);
    let shown = output.to_string_lossy();
    let result = result.map_err(|err| format!("{shown}: {}", describe(&err)))?;
    diff.arg("--sdiff-merge-assist")
        .arg("--")
        .args([path(&left), path(&right)]);
    let mut child = diff.stdout(Stdio::piped()).spawn().map_err(failed)?;
    let shows = child.stdout.take().ok_or("no pipe")?;
    let mut merge = Merge {
        left: left_file,
        right: right_file,
        out: BufWriter::new(result),
        hides_common,
    };
    let is_done = merge
        .run(BufReader::new(shows))
        .map_err(|err| describe(&err))?;
    merge
        .out
        .flush()
        .map_err(|err| format!("{shown}: {}", describe(&err)))?;
    if !is_done {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(2);
    }
    let status = child.wait().map_err(failed)?;
    Ok(status.code().map_or(2, |it| it as u8))
}

struct Lines {
    name: String,
    input: BufReader<File>,
    /// How many lines were read.
    at: usize,
}

impl Lines {
    fn take(&mut self, count: usize) -> io::Result<Vec<u8>> {
        let mut lines = Vec::new();
        for _ in 0..count {
            self.input.read_until(b'\n', &mut lines)?;
        }
        self.at += count;
        Ok(lines)
    }
}

struct Merge {
    left: Lines,
    right: Lines,
    out: BufWriter<File>,
    hides_common: bool,
}

impl Merge {
    /// Goes through what `diff` says. Returns whether it came to the end.
    fn run(&mut self, mut shows: impl BufRead) -> io::Result<bool> {
        let mut line = String::new();
        loop {
            line.clear();
            if shows.read_line(&mut line)? == 0 {
                return Ok(true);
            }
            // The kind of a block, and how many lines it has on both sides.
            let kind = line.remove(0);
            let numbers = line.trim_end().split_once(',');
            let numbers = numbers.and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
            let Some((left, right)) = numbers else {
                return Err(io::Error::other("what 'diff' says makes no sense"));
            };
            let mut text = Vec::new();
            for _ in 0..usize::max(left, right) {
                shows.read_until(b'\n', &mut text)?;
            }
            let is_common = kind == 'i';
            if !is_common || !self.hides_common {
                io::stdout().write_all(&text)?;
            }
            let left = self.left.take(left)?;
            let right = self.right.take(right)?;
            if is_common {
                self.out.write_all(&left)?;
            } else if !self.ask(&left, &right)? {
                return Ok(false);
            }
        }
    }

    fn ask(&mut self, left: &[u8], right: &[u8]) -> io::Result<bool> {
        loop {
            print!("%");
            io::stdout().flush()?;
            let mut line = String::new();
            if io::stdin().lock().read_line(&mut line)? == 0 {
                return Ok(false);
            }
            let count = |lines: &[u8]| lines.split_inclusive(|it| *it == b'\n').count();
            let title = |sign: &str, side: &Lines, lines: &[u8]| {
                let last = side.at;
                let first = (last + 1).saturating_sub(count(lines));
                let place = if first < last {
                    format!("{first},{last}")
                } else {
                    last.to_string()
                };
                format!("{sign} {} {place}\n", side.name).into_bytes()
            };
            let text = match line.trim() {
                "l" | "1" => left.to_vec(),
                "r" | "2" => right.to_vec(),
                "s" | "v" => {
                    self.hides_common = line.trim() == "s";
                    continue;
                }
                "q" => return Ok(false),
                "e" => edited(b"")?,
                "el" | "e1" => edited(left)?,
                "er" | "e2" => edited(right)?,
                "eb" => edited(&[left, right].concat())?,
                "ed" => edited(
                    &[
                        &title("---", &self.left, left),
                        left,
                        &title("+++", &self.right, right),
                        right,
                    ]
                    .concat(),
                )?,
                _ => {
                    print!("{COMMANDS}");
                    continue;
                }
            };
            self.out.write_all(&text)?;
            return Ok(true);
        }
    }
}

/// Lets somebody change a text.
fn edited(text: &[u8]) -> io::Result<Vec<u8>> {
    let place = env::temp_dir().join(format!("sdiff.{}", std::process::id()));
    File::create_new(&place)?.write_all(text)?;
    let editor = env::var_os("EDITOR")
        .filter(|it| !it.is_empty())
        .unwrap_or("edit".into());
    // An editor can be set with options.
    let mut command = Command::new("sh");
    command
        .args(["-c", "exec $0 \"$1\""])
        .arg(editor)
        .arg(&place);
    let status = command.status();
    let mut result = Vec::new();
    let read = File::open(&place).and_then(|mut file| file.read_to_end(&mut result));
    fs::remove_file(&place)?;
    if !status?.success() {
        return Err(io::Error::other("the editor has failed"));
    }
    read.map(|_| result)
}
