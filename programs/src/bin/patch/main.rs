//! Applies changes that `diff` has written to files.

mod read;

use std::{
    fs,
    io::{self, BufRead, Read, Write},
    os::unix::fs::PermissionsExt,
    process::ExitCode,
};

use read::{Hunk, Mark, Name, Patch, Reader};
use ristux_programs::{
    args::{self, Known},
    describe, path,
};

const HELP: &str = "\
Usage: patch [OPTION]... [FILE [PATCH]]
Apply the changes in PATCH, or in the standard input, to the files that it names
or to FILE. It can be in the format of `diff -u`, `diff -c`, or `diff`.

  -p, --strip=NUM         take NUM directories away from the names in the patch;
                          without it, only the last part of a name is used
  -R, --reverse           undo the changes
  -N, --forward           skip changes that were already made
  -i, --input=PATCH       read the patch from this file
  -d, --directory=DIR     go to DIR first
  -o, --output=FILE       write the result to FILE; `-` is the standard output
  -r, --reject-file=FILE  write what does not fit to FILE
  -b, --backup            keep the old files, with .orig after the name
  -z, --suffix=SUFFIX     use SUFFIX in place of .orig
  -F, --fuzz=NUM          let up to NUM lines around a change differ (2)
  -l, --ignore-whitespace the number of blanks does not matter
  -E, --remove-empty-files  remove files that are empty afterwards
      --dry-run           only say what would happen
  -s, --quiet, --silent   say only what goes wrong
  -t, --batch             ask nothing; undo changes that were already made
  -f, --force             ask nothing; try all changes
  -u, -c, -n              accepted; the format is found out anyway

The exit status is 0 if all changes were made, 1 if some did not fit, and 2 for
errors.
";

const KNOWN: Known = Known {
    short: "bB:cd:eEfF:g:i:lnNo:p:r:RstTuvV:Y:z:Z",
    long: &[
        ("strip=", 'p'),
        ("reverse", 'R'),
        ("forward", 'N'),
        ("input=", 'i'),
        ("directory=", 'd'),
        ("output=", 'o'),
        ("reject-file=", 'r'),
        ("backup", 'b'),
        ("suffix=", 'z'),
        ("fuzz=", 'F'),
        ("ignore-whitespace", 'l'),
        ("remove-empty-files", 'E'),
        ("dry-run", '\u{1}'),
        ("quiet", 's'),
        ("silent", 's'),
        ("batch", 't'),
        ("force", 'f'),
        ("unified", 'u'),
        ("context", 'c'),
        ("normal", 'n'),
        ("backup-if-mismatch", '\u{2}'),
        ("no-backup-if-mismatch", '\u{3}'),
        ("binary", '\u{7f}'),
        ("verbose", '\u{4}'),
        ("posix", '\u{4}'),
        ("set-time", 'T'),
        ("set-utc", 'Z'),
        ("help", '\u{5}'),
        ("version", 'v'),
    ],
    stops_early: false,
};

#[derive(Default)]
struct Program {
    strip: Option<usize>,
    is_reversed: bool,
    is_forward: bool,
    output: Option<Vec<u8>>,
    rejects: Option<Vec<u8>>,
    keeps_old: bool,
    keeps_if_different: bool,
    suffix: Vec<u8>,
    fuzz: usize,
    /// Whether returns before line ends stay in the patch.
    is_binary: bool,
    ignores_blanks: bool,
    removes_empty: bool,
    only_tries: bool,
    is_quiet: bool,
    is_batch: bool,
    is_forced: bool,
    file: Option<Vec<u8>>,
    /// Whether everything did fit so far.
    is_fine: bool,
}

/// What became of a file: its lines, and for each change that did not fit its number.
struct Outcome {
    lines: Vec<Vec<u8>>,
    failed: Vec<usize>,
    /// Whether some changes were found elsewhere, or only nearly.
    is_moved: bool,
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            let _ = io::stdout().flush();
            eprintln!("patch: {message}");
            ExitCode::from(2)
        }
    }
}

fn shown(name: &[u8]) -> String {
    let text = String::from_utf8_lossy(name);
    let is_plain = |char: char| char.is_alphanumeric() || "-_=./,:+@%^".contains(char);
    match text.chars().all(is_plain) {
        true => text.into_owned(),
        false => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

fn run() -> Result<bool, String> {
    let hint =
        |message: String| format!("{message}\npatch: Try 'patch --help' for more information.");
    let found = KNOWN.parse(args::all()).map_err(hint)?;
    let mut program = Program {
        fuzz: 2,
        is_binary: false,
        suffix: b".orig".to_vec(),
        is_fine: true,
        keeps_if_different: true,
        ..Program::default()
    };
    let mut input = None;
    let mut directory = None;
    for (letter, value) in found.options {
        let text = value.unwrap_or_default();
        let number = |what: &str| {
            let text = String::from_utf8_lossy(&text);
            text.parse()
                .map_err(|_| hint(format!("**** {what} {text} is not a number")))
        };
        match letter {
            'p' => program.strip = Some(number("strip count")?),
            '\u{7f}' => program.is_binary = true,
            'F' => program.fuzz = number("fuzz factor")?,
            'R' => program.is_reversed = true,
            'N' => program.is_forward = true,
            'i' => input = Some(text),
            'd' => directory = Some(text),
            'o' => program.output = Some(text),
            'r' => program.rejects = Some(text),
            'b' => program.keeps_old = true,
            'z' => program.suffix = text,
            'l' => program.ignores_blanks = true,
            'E' => program.removes_empty = true,
            's' => program.is_quiet = true,
            't' => program.is_batch = true,
            'f' => program.is_forced = true,
            '\u{1}' => program.only_tries = true,
            '\u{2}' => program.keeps_if_different = true,
            '\u{3}' => program.keeps_if_different = false,
            '\u{5}' => {
                print!("{HELP}");
                return Ok(true);
            }
            'v' => {
                println!("patch (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(true);
            }
            'e' | 'g' | 'B' | 'V' | 'Y' => {
                return Err(hint(format!("option -- '{letter}' is not supported")));
            }
            _ => {}
        }
    }
    let mut rest = found.rest.into_iter();
    program.file = rest.next();
    input = input.or_else(|| rest.next());
    if let Some(extra) = rest.next() {
        return Err(hint(format!(
            "{}: extra operand",
            String::from_utf8_lossy(&extra)
        )));
    }
    if let Some(directory) = directory {
        std::env::set_current_dir(path(&directory)).map_err(|err| {
            format!(
                "**** Can't change to directory {} : {}",
                shown(&directory),
                describe(&err)
            )
        })?;
    }
    let mut text = match input {
        Some(name) if name != b"-" => fs::read(path(&name)).map_err(|err| {
            format!(
                "**** Can't open patch file {} : {}",
                shown(&name),
                describe(&err)
            )
        })?,
        _ => {
            let mut text = Vec::new();
            io::stdin()
                .lock()
                .read_to_end(&mut text)
                .map_err(|err| format!("**** read error : {}", describe(&err)))?;
            text
        }
    };
    // Mail and some editors add returns to all lines, also to those of the patch itself.
    let has_returns = text
        .split(|byte| *byte == b'\n')
        .any(|line| line.starts_with(b"--- ") && line.ends_with(b"\r"));
    if has_returns && !program.is_binary {
        if !program.is_quiet {
            println!("(Stripping trailing CRs from patch; use --binary to disable.)");
        }
        let lines = text.split_inclusive(|byte| *byte == b'\n');
        let lines = lines.flat_map(|line| match line.strip_suffix(b"\r\n") {
            Some(line) => [line, b"\n"],
            None => [line, b""],
        });
        text = lines.collect::<Vec<_>>().concat();
    }
    let mut reader = Reader::new(&text);
    let mut has_any = false;
    loop {
        match reader.next() {
            Ok(Some(patch)) => {
                has_any = true;
                program.apply(patch, &reader.lines)?;
            }
            Ok(None) => break,
            Err(message) => return Err(message),
        }
    }
    if !has_any && !text.is_empty() {
        return Err(String::from(
            "**** Only garbage was found in the patch input.",
        ));
    }
    Ok(program.is_fine)
}

/// Asks somebody at the terminal, if there is one.
fn ask(question: &str) -> Option<String> {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let terminal = fs::File::open("/dev/tty");
    let has_answer = terminal.is_ok_and(|file| {
        io::BufReader::new(file)
            .read_line(&mut answer)
            .is_ok_and(|len| len > 0)
    });
    if !has_answer {
        println!();
        return None;
    }
    Some(answer.trim().to_owned())
}

fn exists(name: &[u8]) -> bool {
    path(name).is_file()
}

impl Program {
    fn say(&self, text: &str) {
        if !self.is_quiet {
            println!("{text}");
        }
    }

    /// A name without the directories that `-p` takes away.
    fn stripped(&self, name: &[u8]) -> Option<Vec<u8>> {
        if name == b"/dev/null" {
            return None;
        }
        let mut rest = name;
        let mut left = self.strip.unwrap_or(usize::MAX);
        while left > 0 {
            let Some(at) = rest.iter().position(|byte| *byte == b'/') else {
                break;
            };
            let len = rest[at..].iter().take_while(|byte| **byte == b'/').count();
            rest = &rest[at + len..];
            left -= 1;
        }
        if left > 0 && self.strip.is_some() || rest.is_empty() {
            return None;
        }
        Some(rest.to_vec())
    }

    /// Whether a name leads to something below this directory.
    fn is_inside(name: &[u8]) -> bool {
        !name.starts_with(b"/") && name.split(|byte| *byte == b'/').all(|part| part != b"..")
    }

    /// Decides which file the changes are for.
    fn choose(&self, patch: &Patch) -> Option<Vec<u8>> {
        if let Some(file) = &self.file {
            return Some(file.clone());
        }
        let name = |name: &Option<Name>| name.as_ref().and_then(|name| self.stripped(&name.text));
        let names: Vec<Vec<u8>> = [&patch.old, &patch.new, &patch.index]
            .into_iter()
            .filter_map(name)
            .collect();
        for (at, name) in names.iter().enumerate() {
            if !Self::is_inside(name) && !names[..at].contains(name) {
                println!(
                    "Ignoring potentially dangerous file name {}",
                    String::from_utf8_lossy(name)
                );
            }
        }
        let names: Vec<_> = names
            .into_iter()
            .filter(|name| Self::is_inside(name))
            .collect();
        if patch.from_git && (patch.is_moved || patch.is_copied) {
            return names.into_iter().next();
        }
        // The one with the fewest directories, then the shortest one.
        let depth = |name: &Vec<u8>| {
            let parts = name.split(|byte| *byte == b'/');
            let last = parts.clone().next_back().map_or(0, <[u8]>::len);
            (parts.count(), last, name.len())
        };
        let best = names
            .iter()
            .filter(|name| exists(name))
            .min_by_key(|name| depth(name));
        if let Some(best) = best {
            return Some(best.clone());
        }
        let creates = patch.is_created
            || patch.old.as_ref().is_some_and(|old| old.is_missing)
            || patch.new.as_ref().is_some_and(|new| new.is_missing) && self.is_reversed
            || patch
                .hunks
                .first()
                .is_some_and(|hunk| hunk.len(Mark::Old) == 0 && hunk.old_start == 0);
        names.into_iter().filter(|_| creates).min_by_key(depth)
    }

    fn apply(&mut self, mut patch: Patch, lines: &[&[u8]]) -> Result<(), String> {
        let count = patch.hunks.len();
        let plural = |count: usize| if count == 1 { "hunk" } else { "hunks" };
        let Some(mut file) = self.choose(&patch) else {
            println!(
                "can't find file to patch at input line {}",
                patch.first_line + 1
            );
            println!(
                "Perhaps you {} or --strip option?",
                if self.strip.is_some() {
                    "used the wrong -p"
                } else {
                    "should have used the -p"
                }
            );
            println!("The text leading up to this was:\n--------------------------");
            for line in &lines[patch.start..patch.first_line.max(patch.start)] {
                println!("|{}", String::from_utf8_lossy(line).trim_end_matches('\n'));
            }
            println!("--------------------------");
            let is_asked = !self.is_batch && !self.is_forced;
            let answer = if is_asked {
                ask("File to patch: ")
            } else {
                None
            };
            match answer.filter(|answer| !answer.is_empty()) {
                Some(answer) if exists(answer.as_bytes()) => {
                    return self.apply_to(patch, answer.into_bytes());
                }
                _ => {}
            }
            if is_asked {
                ask("Skip this patch? [y] ");
            }
            println!("Skipping patch.");
            println!("{count} out of {count} {} ignored", plural(count));
            self.is_fine = false;
            return Ok(());
        };
        if patch.is_binary {
            println!("File {}: git binary diffs are not supported.", shown(&file));
            self.is_fine = false;
            return Ok(());
        }
        if patch.from_git && (patch.is_moved || patch.is_copied) {
            let name =
                |name: &Option<Name>| name.as_ref().and_then(|name| self.stripped(&name.text));
            let (mut old, mut new) = (name(&patch.old), name(&patch.new));
            if self.is_reversed {
                std::mem::swap(&mut old, &mut new);
            }
            let (Some(old), Some(new)) = (old, new) else {
                return Err(String::from("**** the names of a moved file are missing"));
            };
            if !Self::is_inside(&old) || !Self::is_inside(&new) {
                return Err(String::from("**** a file would leave this directory"));
            }
            if !(self.is_reversed && patch.is_copied) {
                let word = if patch.is_moved { "renamed" } else { "copied" };
                self.say(&format!(
                    "patching file {} ({word} from {})",
                    shown(&new),
                    shown(&old)
                ));
                if !self.only_tries {
                    self.make_directories(&new)?;
                    let fail = |err: io::Error| {
                        format!(
                            "**** Can't move file {} to {} : {}",
                            shown(&old),
                            shown(&new),
                            describe(&err)
                        )
                    };
                    if patch.is_moved {
                        fs::rename(path(&old), path(&new)).map_err(fail)?;
                    } else {
                        fs::copy(path(&old), path(&new)).map_err(fail)?;
                    }
                    file = new;
                } else {
                    file = old;
                }
                let is_quiet = std::mem::replace(&mut self.is_quiet, true);
                patch.is_moved = false;
                let result = self.apply_to(patch, file);
                self.is_quiet = is_quiet;
                return result;
            }
            file = old;
            patch.is_created = true;
        }
        self.apply_to(patch, file)
    }

    fn make_directories(&self, file: &[u8]) -> Result<(), String> {
        let path = path(file);
        let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        else {
            return Ok(());
        };
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "**** Can't create directory {} : {}",
                parent.display(),
                describe(&err)
            )
        })
    }

    fn apply_to(&mut self, mut patch: Patch, file: Vec<u8>) -> Result<(), String> {
        let name = shown(&file);
        let old_text = match fs::read(path(&file)) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(format!("**** Can't open file {name} : {}", describe(&err))),
        };
        let mode = fs::metadata(path(&file))
            .ok()
            .map(|meta| meta.permissions().mode() & 0o7777);
        let is_plain = fs::symlink_metadata(path(&file)).map_or(true, |meta| meta.is_file());
        if !is_plain && self.file.as_ref() != Some(&b"-".to_vec()) {
            // A link could lead out of the directory.
            println!("File {name} is not a regular file -- refusing to patch");
            let count = patch.hunks.len();
            let all: Vec<usize> = (0..count).collect();
            let place = self.reject(&patch, &file, &all)?;
            println!(
                "{count} out of {count} {} ignored{place}",
                if count == 1 { "hunk" } else { "hunks" }
            );
            self.is_fine = false;
            return Ok(());
        }
        let target = self.output.clone().unwrap_or_else(|| file.clone());
        let lines: Vec<&[u8]> = old_text
            .as_deref()
            .unwrap_or_default()
            .split_inclusive(|byte| *byte == b'\n')
            .collect();
        let is_new = |patch: &Patch| {
            patch
                .hunks
                .first()
                .is_some_and(|hunk| hunk.old_start == 0 && hunk.len(Mark::Old) == 0)
        };
        if self.is_reversed {
            patch.hunks.iter_mut().for_each(Hunk::turn);
            std::mem::swap(&mut patch.old, &mut patch.new);
            std::mem::swap(&mut patch.is_created, &mut patch.is_deleted);
            if patch.is_created || patch.is_deleted {
                patch.new_mode = None;
            }
        }
        let was_missing = patch.is_created || patch.old.as_ref().is_none_or(|name| name.is_missing);
        let creates_again = was_missing && is_new(&patch) && !lines.is_empty();
        let verb = if self.only_tries {
            "checking"
        } else {
            "patching"
        };
        match target == b"-" {
            _ if creates_again && self.is_forward
                || creates_again && !self.is_batch && !self.is_forced => {}
            true if self.is_quiet => {}
            true => eprintln!("patching file - (read from {name})"),
            false if target != file => self.say(&format!(
                "{verb} file {} (read from {name})",
                shown(&target)
            )),
            false => self.say(&format!("{verb} file {name}")),
        }
        let count = patch.hunks.len();
        let plural = |count: usize| if count == 1 { "hunk" } else { "hunks" };
        // The first change tells whether all of them were already made.
        let mut is_skipped = false;
        if let Some(first) = patch.hunks.first() {
            let mut turned = first.clone();
            turned.turn();
            // How much has to differ until the change fits.
            let fits = |hunk: &Hunk| {
                (0..=self.fuzz)
                    .find(|fuzz| self.find(hunk, &lines, 0, 0, *fuzz).is_some())
                    .unwrap_or(usize::MAX)
            };
            if creates_again || fits(&turned) < fits(first) {
                let text = match (creates_again, self.is_reversed) {
                    (true, _) => format!(
                        "The next patch would create the file {name},\nwhich already exists!"
                    ),
                    (_, true) => String::from("Unreversed patch detected!"),
                    (_, false) => String::from("Reversed (or previously applied) patch detected!"),
                };
                let is_yes = |answer: Option<String>| {
                    answer.is_some_and(|answer| answer.starts_with(['y', 'Y']))
                };
                let assume = if self.is_reversed {
                    "Ignore -R?"
                } else {
                    "Assume -R?"
                };
                if self.is_forward {
                    println!("{text}  Skipping patch.");
                    is_skipped = true;
                } else if self.is_forced {
                    // All of them get tried.
                } else if self.is_batch || is_yes(ask(&format!("{text}  {assume} [n] "))) {
                    if self.is_batch {
                        println!(
                            "{text}  {}",
                            if self.is_reversed {
                                "Ignoring -R."
                            } else {
                                "Assuming -R."
                            }
                        );
                    }
                    patch.hunks.iter_mut().for_each(Hunk::turn);
                    std::mem::swap(&mut patch.old, &mut patch.new);
                } else if !is_yes(ask("Apply anyway? [n] ")) {
                    println!("Skipping patch.");
                    is_skipped = true;
                }
            }
        }
        if is_skipped {
            let all: Vec<usize> = (0..count).collect();
            let place = match creates_again {
                true => String::new(),
                false => self.reject(&patch, &file, &all)?,
            };
            println!("{count} out of {count} {} ignored{place}", plural(count));
            self.is_fine = false;
            return Ok(());
        }
        let outcome = self.change(&patch, &lines);
        if !outcome.failed.is_empty() {
            let place = self.reject(&patch, &file, &outcome.failed)?;
            println!(
                "{} out of {count} {} FAILED{place}",
                outcome.failed.len(),
                plural(count)
            );
            self.is_fine = false;
        }
        if self.only_tries {
            return Ok(());
        }
        let text = outcome.lines.concat();
        let removes = text.is_empty()
            && outcome.failed.is_empty()
            && (self.removes_empty
                || patch.is_deleted
                || patch.new.as_ref().is_some_and(|new| new.is_missing));
        let is_moved = outcome.is_moved || !outcome.failed.is_empty();
        if self.output.is_none()
            && (self.keeps_old || self.keeps_if_different && is_moved && old_text.is_some())
        {
            let backup = [file.as_slice(), &self.suffix].concat();
            fs::write(path(&backup), old_text.as_deref().unwrap_or_default()).map_err(|err| {
                format!(
                    "**** Can't create file {} : {}",
                    shown(&backup),
                    describe(&err)
                )
            })?;
        }
        if target == b"-" {
            return io::stdout()
                .write_all(&text)
                .map_err(|err| format!("**** write error : {}", describe(&err)));
        }
        if removes && self.output.is_none() {
            if old_text.is_some() {
                fs::remove_file(path(&file))
                    .map_err(|err| format!("**** Can't remove file {name} : {}", describe(&err)))?;
                self.remove_directories(&file);
            }
            return Ok(());
        }
        let is_same = old_text.as_deref() == Some(text.as_slice()) && self.output.is_none();
        if !is_same {
            self.make_directories(&target)?;
            self.write(&target, &text, mode)?;
        }
        if let Some(mode) = patch.new_mode {
            let mode = fs::Permissions::from_mode(mode & 0o777);
            fs::set_permissions(path(&target), mode).map_err(|err| {
                format!(
                    "**** Can't set permissions on file {} : {}",
                    shown(&target),
                    describe(&err)
                )
            })?;
        }
        Ok(())
    }

    /// Writes a file under another name first, so that nobody finds half of it.
    fn write(&self, file: &[u8], text: &[u8], mode: Option<u32>) -> Result<(), String> {
        let fail = |err: io::Error| {
            format!(
                "**** Can't create file {} : {}",
                shown(file),
                describe(&err)
            )
        };
        let is_link = fs::symlink_metadata(path(file)).is_ok_and(|meta| meta.is_symlink());
        if is_link || self.output.is_some() {
            return fs::write(path(file), text).map_err(fail);
        }
        let other = [file, format!(".patch{}", std::process::id()).as_bytes()].concat();
        let result = fs::write(path(&other), text)
            .and_then(|()| match mode {
                Some(mode) => fs::set_permissions(path(&other), fs::Permissions::from_mode(mode)),
                None => Ok(()),
            })
            .and_then(|()| fs::rename(path(&other), path(file)));
        result.map_err(|err| {
            let _ = fs::remove_file(path(&other));
            fail(err)
        })
    }

    /// Removes the directories that a file was the last one in.
    fn remove_directories(&self, file: &[u8]) {
        let path = path(file);
        for parent in path.ancestors().skip(1) {
            if parent.as_os_str().is_empty() || fs::remove_dir(parent).is_err() {
                break;
            }
        }
    }

    fn change(&self, patch: &Patch, lines: &[&[u8]]) -> Outcome {
        let mut outcome = Outcome {
            lines: Vec::new(),
            failed: Vec::new(),
            is_moved: false,
        };
        // Up to where the old lines were used, and how far the last change was from its place.
        let mut used = 0;
        let mut offset = 0_isize;
        for (index, hunk) in patch.hunks.iter().enumerate() {
            let found = (0..=self.fuzz).find_map(|fuzz| {
                let found = self.find(hunk, lines, used, offset, fuzz)?;
                Some((found, fuzz))
            });
            let Some((start, fuzz)) = found else {
                outcome.failed.push(index);
                let place = hunk.old_start.max(1).saturating_add_signed(offset);
                println!("Hunk #{} FAILED at {place}.", index + 1);
                continue;
            };
            let grown = outcome.lines.len() as isize - used as isize;
            outcome
                .lines
                .extend(lines[used..start].iter().map(|line| line.to_vec()));
            let expected = hunk.old_start as isize - isize::from(hunk.len(Mark::Old) > 0);
            offset = start as isize - expected;
            if offset != 0 || fuzz > 0 {
                outcome.is_moved = true;
                let place = start as isize + grown + 1;
                let mut text = format!("Hunk #{} succeeded at {place}", index + 1);
                if fuzz > 0 {
                    text += &format!(" with fuzz {fuzz}");
                }
                if offset != 0 {
                    let plural = if offset.abs() == 1 { "line" } else { "lines" };
                    text += &format!(" (offset {offset} {plural})");
                }
                self.say(&(text + "."));
            }
            let mut at = start;
            for (mark, text) in &hunk.lines {
                match mark {
                    // Where only nearly the same was found, the file keeps what it has.
                    Mark::Both => outcome.lines.push(lines[at].to_vec()),
                    Mark::Old => {}
                    Mark::New => outcome.lines.push(text.clone()),
                }
                at += usize::from(*mark != Mark::New);
            }
            used = at;
        }
        outcome
            .lines
            .extend(lines[used..].iter().map(|line| line.to_vec()));
        // Something that follows the last line of before needs a line of its own.
        let count = outcome.lines.len();
        for line in outcome.lines.iter_mut().take(count.saturating_sub(1)) {
            if !line.ends_with(b"\n") {
                line.push(b'\n');
            }
        }
        outcome
    }

    /// Finds the place of a change, with so many lines at its ends that may differ.
    fn find(
        &self,
        hunk: &Hunk,
        lines: &[&[u8]],
        used: usize,
        offset: isize,
        fuzz: usize,
    ) -> Option<usize> {
        let old: Vec<&[u8]> = hunk.side(Mark::Old).collect();
        let is_both = |line: &&(Mark, Vec<u8>)| line.0 == Mark::Both;
        let before = hunk.lines.iter().take_while(is_both).count();
        let after = hunk.lines.iter().rev().take_while(is_both).count();
        let context = before.max(after);
        if fuzz > context {
            return None;
        }
        // The side with fewer lines around it is at an end of the file.
        let skip_start = (fuzz + before).checked_sub(context);
        let skip_end = (fuzz + after).checked_sub(context);
        let fits = |start: usize| {
            let skip = skip_start.unwrap_or(0);
            let end = old.len() - skip_end.unwrap_or(0).min(old.len());
            start >= used
                && start + old.len() <= lines.len()
                && (skip..end.max(skip)).all(|at| self.is_same(old[at], lines[start + at]))
        };
        let expected = hunk.old_start as isize - isize::from(!old.is_empty());
        let guess = (expected + offset).max(0) as usize;
        if skip_start.is_none() && hunk.old_start <= 1 {
            return Some(0).filter(|start| fits(*start));
        }
        if skip_end.is_none() {
            return lines
                .len()
                .checked_sub(old.len())
                .filter(|start| fits(*start));
        }
        if fits(guess) {
            return Some(guess);
        }
        let furthest = lines.len().max(guess);
        (1..=furthest).find_map(|distance| {
            let after = Some(guess + distance).filter(|start| fits(*start));
            after.or_else(|| guess.checked_sub(distance).filter(|start| fits(*start)))
        })
    }

    fn is_same(&self, left: &[u8], right: &[u8]) -> bool {
        if left == right {
            return true;
        }
        if !self.ignores_blanks {
            return false;
        }
        let words = |line: &[u8]| {
            let has_start = line.first().is_some_and(|byte| b" \t".contains(byte));
            let words: Vec<Vec<u8>> = line
                .split(u8::is_ascii_whitespace)
                .filter(|word| !word.is_empty())
                .map(<[u8]>::to_vec)
                .collect();
            (has_start, words)
        };
        words(left) == words(right)
    }

    /// Writes changes that did not fit to a file, and gives the end of the message about it.
    fn reject(&self, patch: &Patch, file: &[u8], failed: &[usize]) -> Result<String, String> {
        if self.only_tries {
            return Ok(String::new());
        }
        let target = self
            .rejects
            .clone()
            .unwrap_or_else(|| [self.output.as_deref().unwrap_or(file), b".rej"].concat());
        if target == b"-" || failed.is_empty() {
            return Ok(String::new());
        }
        let mut text = Vec::new();
        let name = |name: &Option<Name>| match name {
            Some(name) => [file, &name.time].concat(),
            None => file.to_vec(),
        };
        text.extend(
            [
                b"--- ",
                name(&patch.old).as_slice(),
                b"\n+++ ",
                &name(&patch.new),
                b"\n",
            ]
            .concat(),
        );
        for index in failed {
            let hunk = &patch.hunks[*index];
            let range = |start: usize, len: usize| match len {
                1 => start.to_string(),
                _ => format!("{start},{len}"),
            };
            let old = range(hunk.old_start, hunk.len(Mark::Old));
            let new = range(hunk.new_start, hunk.len(Mark::New));
            text.extend(format!("@@ -{old} +{new} @@").as_bytes());
            text.extend(&hunk.title);
            text.push(b'\n');
            for (mark, line) in &hunk.lines {
                text.push(match mark {
                    Mark::Both => b' ',
                    Mark::Old => b'-',
                    Mark::New => b'+',
                });
                text.extend(line);
                if !line.ends_with(b"\n") {
                    text.extend(b"\n\\ No newline at end of file\n");
                }
            }
        }
        fs::write(path(&target), text).map_err(|err| {
            format!(
                "**** Can't create file {} : {}",
                shown(&target),
                describe(&err)
            )
        })?;
        Ok(format!(" -- saving rejects to file {}", shown(&target)))
    }
}
