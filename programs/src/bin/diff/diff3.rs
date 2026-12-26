//! `diff3`, which compares two files with the one that both come from.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufWriter, Read, Write},
    ops::Range,
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, path,
};

use crate::compare::{Change, changes};

const HELP: &str = "\
Usage: diff3 [OPTION]... MYFILE OLDFILE YOURFILE
Compare three files line by line. One of them can be -, the standard input.

  -A, --show-all            show all changes, with conflicts in brackets, as commands for ed
  -e, --ed                  commands for ed that put the changes from OLDFILE to YOURFILE
                              into MYFILE
  -E, --show-overlap        the same, with conflicts in brackets
  -3, --easy-only           the same as -e, but only changes without conflicts
  -x, --overlap-only        the same, but only conflicts
  -X                        the same as -x
  -i                        put w and q at the end of the commands
  -m, --merge               show the merged file instead of commands (with -A)
  -a, --text                accepted; all files are texts here
      --strip-trailing-cr   leave out carriage returns at the ends of lines
  -T, --initial-tab         begin lines with a tab
  -L, --label=LABEL         use LABEL in place of a file name, up to three times

The exit status is 0 if all is fine, 1 for conflicts, and 2 for trouble.
";

const KNOWN: Known = Known {
    short: "aeimTxAEL:X3v",
    long: &[
        ("show-all", 'A'),
        ("ed", 'e'),
        ("show-overlap", 'E'),
        ("easy-only", '3'),
        ("overlap-only", 'x'),
        ("merge", 'm'),
        ("text", 'a'),
        ("strip-trailing-cr", 'r'),
        ("initial-tab", 'T'),
        ("label=", 'L'),
        ("diff-program=", 'a'),
        ("help", 'h'),
        ("version", 'v'),
    ],
    stops_early: false,
};

/// Lines that are not the same in all three files. The ranges are for the three of them.
struct Block {
    lines: [Range<usize>; 3],
    /// The file that differs from the other two, if two are the same.
    odd: Option<usize>,
}

/// Which files are compared with the common one, and with what result.
struct Side {
    file: usize,
    changes: Vec<Change>,
    /// The next change.
    at: usize,
}

impl Side {
    fn next(&self) -> Option<&Change> {
        self.changes.get(self.at)
    }

    /// Where a line of the common file is in this one, from the last change before it.
    fn place(&self, line: usize, last: Option<&Change>) -> usize {
        last.map_or(line, |it| line - (it.old + it.removed) + it.new + it.added)
    }
}

fn blocks(files: &[Vec<&[u8]>; 3], common: usize) -> Vec<Block> {
    let mut numbers = HashMap::new();
    let ids = files.each_ref().map(|lines| {
        let mut ids = Vec::with_capacity(lines.len());
        for line in lines {
            let next = numbers.len() as u32;
            ids.push(*numbers.entry(*line).or_insert(next));
        }
        ids
    });
    let mut sides = [0, 3 - common].map(|file| Side {
        file,
        changes: changes(&ids[common], &ids[file], false),
        at: 0,
    });
    let mut blocks = Vec::new();
    loop {
        let starts = sides.each_ref().map(|it| it.next().map(|it| it.old));
        let Some(start) = starts.into_iter().flatten().min() else {
            return blocks;
        };
        // Changes that touch each other become one.
        let mut end = start;
        let first = sides.each_ref().map(|it| it.at);
        loop {
            let mut is_done = true;
            for side in &mut sides {
                while let Some(change) = side.next().filter(|it| it.old <= end) {
                    end = end.max(change.old + change.removed);
                    side.at += 1;
                    is_done = false;
                }
            }
            if is_done {
                break;
            }
        }
        let mut lines = [0..0, 0..0, 0..0];
        lines[common] = start..end;
        for (side, first) in sides.iter().zip(first) {
            let last = first.checked_sub(1).and_then(|it| side.changes.get(it));
            // The first change has the same distance from the start of the block in both files.
            let from = side.place(start, last);
            let last = side.at.checked_sub(1).and_then(|it| side.changes.get(it));
            lines[side.file] = from..side.place(end, last);
        }
        let is_same = |a: usize, b: usize| files[a][lines[a].clone()] == files[b][lines[b].clone()];
        let odd = if sides[0].at == first[0] {
            Some(sides[1].file)
        } else if sides[1].at == first[1] {
            Some(sides[0].file)
        } else {
            is_same(sides[0].file, sides[1].file).then_some(common)
        };
        blocks.push(Block { lines, odd });
    }
}

#[derive(Default)]
struct Options {
    is_merged: bool,
    is_script: bool,
    /// Whether conflicts get brackets, and whether they have the lines of the old file.
    has_brackets: bool,
    has_old: bool,
    only_conflicts: bool,
    only_easy: bool,
    has_end: bool,
    has_tab: bool,
}

impl Options {
    /// Whether a block belongs into the result, and then whether it is a conflict.
    fn takes(&self, block: &Block) -> Option<bool> {
        match block.odd {
            Some(0) => None,
            // Both have changed the old file in the same way.
            Some(1) => self.has_old.then_some(true),
            Some(_) => (!self.only_conflicts).then_some(false),
            None => (!self.only_easy).then_some(self.has_brackets),
        }
    }
}

pub fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("diff3: {message}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<u8, String> {
    let wrong = |text: String| format!("{text}\ndiff3: Try 'diff3 --help' for more information.");
    let given = args::all();
    let found = KNOWN.parse(given.iter().cloned()).map_err(wrong)?;
    let mut options = Options::default();
    let mut labels = Vec::new();
    let mut strips = false;
    let mut kinds = 0;
    for (letter, value) in found.options {
        kinds += u32::from("AeExX3".contains(letter));
        match letter {
            'A' => (options.has_brackets, options.has_old) = (true, true),
            'E' => options.has_brackets = true,
            'x' | 'X' => options.only_conflicts = true,
            '3' => options.only_easy = true,
            'i' => options.has_end = true,
            'm' => options.is_merged = true,
            'r' => strips = true,
            'T' => options.has_tab = true,
            'L' => labels.extend(value),
            'h' => {
                print!("{HELP}");
                return Ok(0);
            }
            'v' => {
                println!("diff3 (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            _ => {}
        }
    }
    if kinds > 1 || labels.len() > 3 {
        let text = if kinds > 1 {
            "incompatible options"
        } else {
            "too many file label options"
        };
        return Err(wrong(text.into()));
    }
    options.is_script = kinds > 0 && !options.is_merged;
    if options.is_merged && kinds == 0 {
        (options.has_brackets, options.has_old) = (true, true);
    }
    let names: [Vec<u8>; 3] = found.rest.try_into().map_err(|rest: Vec<Vec<u8>>| {
        wrong(match rest.get(3) {
            Some(extra) => format!("extra operand '{}'", String::from_utf8_lossy(extra)),
            None => {
                let last = rest.last().cloned().unwrap_or_else(|| b"diff3".to_vec());
                format!("missing operand after '{}'", String::from_utf8_lossy(&last))
            }
        })
    })?;
    if names.iter().filter(|it| *it == b"-").count() > 1 {
        return Err("'-' specified for more than one input file".into());
    }
    let mut contents = Vec::new();
    for name in &names {
        let mut data = Vec::new();
        let result = match name.as_slice() {
            b"-" => io::stdin().read_to_end(&mut data).map(|_| data),
            name => fs::read(path(name)),
        };
        let mut data = result
            .map_err(|err| format!("{}: {}", String::from_utf8_lossy(name), describe(&err)))?;
        if strips {
            let mut lines = data.split_inclusive(|it| *it == b'\n').map(|line| {
                line.strip_suffix(b"\r\n")
                    .map_or(line.to_vec(), |it| [it, b"\n"].concat())
            });
            data = lines.by_ref().flatten().collect();
        }
        contents.push(data);
    }
    let lines = |at: usize| contents[at].split_inclusive(|it| *it == b'\n').collect();
    let files: [Vec<&[u8]>; 3] = [lines(0), lines(1), lines(2)];
    let is_changing = options.is_script || options.is_merged;
    let blocks = blocks(&files, if is_changing { 1 } else { 2 });
    let labels: Vec<Vec<u8>> = (0..3)
        .map(|at| labels.get(at).unwrap_or(&names[at]).clone())
        .collect();
    let mut report = Report {
        out: BufWriter::new(io::stdout().lock()),
        files: &files,
        blocks: &blocks,
        labels: &labels,
        options: &options,
    };
    let has_conflicts = match (options.is_merged, options.is_script) {
        (true, _) => report.merged(),
        (_, true) => report.script(),
        _ => report.normal().map(|()| false),
    };
    let result = has_conflicts.and_then(|it| report.out.flush().map(|()| it));
    let has_conflicts = result.map_err(|err| format!("standard output: {}", describe(&err)))?;
    Ok(has_conflicts.into())
}

struct Report<'a, W> {
    out: W,
    files: &'a [Vec<&'a [u8]>; 3],
    blocks: &'a [Block],
    labels: &'a [Vec<u8>],
    options: &'a Options,
}

impl<'a, W: Write> Report<'a, W> {
    fn lines(&self, block: &Block, file: usize) -> &'a [&'a [u8]] {
        &self.files[file][block.lines[file].clone()]
    }

    fn mark(&mut self, sign: &str, file: usize) -> io::Result<()> {
        writeln!(
            self.out,
            "{sign} {}",
            String::from_utf8_lossy(&self.labels[file])
        )
    }

    fn normal(&mut self) -> io::Result<()> {
        for block in self.blocks {
            match block.odd {
                Some(odd) => writeln!(self.out, "===={}", odd + 1)?,
                None => writeln!(self.out, "====")?,
            }
            // Of two files with the same lines, only the second one shows them.
            let silent = block.odd.map(|odd| usize::from(odd == 0));
            let order = if block.odd == Some(1) {
                [0, 2, 1]
            } else {
                [0, 1, 2]
            };
            for file in order {
                let lines = &block.lines[file];
                match lines.len() {
                    0 => writeln!(self.out, "{}:{}a", file + 1, lines.start)?,
                    1 => writeln!(self.out, "{}:{}c", file + 1, lines.end)?,
                    _ => writeln!(self.out, "{}:{},{}c", file + 1, lines.start + 1, lines.end)?,
                }
                if silent == Some(file) {
                    continue;
                }
                for line in self.lines(block, file) {
                    let start = if self.options.has_tab { "\t" } else { "  " };
                    self.out.write_all(start.as_bytes())?;
                    self.out.write_all(line)?;
                    if !line.ends_with(b"\n") {
                        self.out.write_all(b"\n\\ No newline at end of file\n")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn write(&mut self, lines: &[&[u8]]) -> io::Result<()> {
        lines.iter().try_for_each(|line| self.out.write_all(line))
    }

    /// Writes the first file with the changes in it. Returns whether there are conflicts.
    fn merged(&mut self) -> io::Result<bool> {
        let mut has_conflicts = false;
        let mut done = 0;
        for block in self.blocks {
            let Some(is_conflict) = self.options.takes(block) else {
                continue;
            };
            let own = &block.lines[0];
            self.write(&self.files[0][done..own.start])?;
            if is_conflict {
                has_conflicts = true;
                if block.odd.is_none() {
                    self.mark("<<<<<<<", 0)?;
                    self.write(self.lines(block, 0))?;
                }
                if self.options.has_old {
                    let sign = if block.odd.is_none() {
                        "|||||||"
                    } else {
                        "<<<<<<<"
                    };
                    self.mark(sign, 1)?;
                    self.write(self.lines(block, 1))?;
                }
                writeln!(self.out, "=======")?;
            }
            self.write(self.lines(block, 2))?;
            if is_conflict {
                self.mark(">>>>>>>", 2)?;
            }
            done = own.end;
        }
        self.write(&self.files[0][done..])?;
        Ok(has_conflicts)
    }

    /// Writes lines for `ed`, where a single point would be the end. Returns whether some have got
    /// another point.
    fn dotted(&mut self, lines: &[&[u8]]) -> io::Result<bool> {
        let mut has_points = false;
        for line in lines {
            if line.starts_with(b".") {
                has_points = true;
                self.out.write_all(b".")?;
            }
            self.out.write_all(line)?;
        }
        Ok(has_points)
    }

    /// Ends what is added, and removes the additional points.
    fn end(&mut self, has_points: bool, start: usize, count: usize) -> io::Result<()> {
        writeln!(self.out, ".")?;
        match (has_points, count) {
            (false, _) => Ok(()),
            (true, 1) => writeln!(self.out, "{start}s/^\\.//"),
            (true, _) => writeln!(self.out, "{start},{}s/^\\.//", start + count - 1),
        }
    }

    /// Writes commands for `ed`, from the last line to the first.
    fn script(&mut self) -> io::Result<bool> {
        if self.files[0]
            .last()
            .is_some_and(|line| !line.ends_with(b"\n"))
        {
            eprintln!("diff3: No newline at end of file");
        }
        let mut has_conflicts = false;
        for block in self.blocks.iter().rev() {
            let Some(is_conflict) = self.options.takes(block) else {
                continue;
            };
            let own = block.lines[0].clone();
            let [_, old, new] = [0, 1, 2].map(|file| self.lines(block, file));
            if is_conflict {
                has_conflicts = true;
                writeln!(self.out, "{}a", own.end)?;
                let mut has_points = false;
                if block.odd.is_none() {
                    if self.options.has_old {
                        self.mark("|||||||", 1)?;
                        has_points = self.dotted(old)?;
                    }
                    writeln!(self.out, "=======")?;
                    has_points |= self.dotted(new)?;
                }
                self.mark(">>>>>>>", 2)?;
                self.end(has_points, own.end + 2, old.len() + new.len() + 1)?;
                writeln!(self.out, "{}a", own.start)?;
                self.mark("<<<<<<<", if block.odd.is_none() { 0 } else { 1 })?;
                has_points = false;
                if block.odd.is_some() {
                    has_points = self.dotted(old)?;
                    writeln!(self.out, "=======")?;
                }
                self.end(has_points, own.start + 2, old.len())?;
                continue;
            }
            let command = if new.is_empty() { 'd' } else { 'c' };
            match own.len() {
                0 => writeln!(self.out, "{}a", own.end)?,
                1 => writeln!(self.out, "{}{command}", own.end)?,
                _ => writeln!(self.out, "{},{}{command}", own.start + 1, own.end)?,
            }
            if !new.is_empty() {
                let has_points = self.dotted(new)?;
                self.end(has_points, own.start + 1, new.len())?;
            }
        }
        if self.options.has_end {
            writeln!(self.out, "w\nq")?;
        }
        Ok(has_conflicts)
    }
}
