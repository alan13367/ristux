//! Puts lines or words into columns.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
    format::width_of,
    path,
};

const HELP: &str = "\
Usage: column [OPTION]... [FILE]...
Put lines into columns.

  -t, --table                make a table of the words in the lines
  -s, --separator=CHARS      the words are separated by one of CHARS
  -o, --output-separator=TEXT  put TEXT between the columns (two blanks)
  -N, --table-columns=NAMES  the names of the columns, with commas between them
  -d, --table-noheadings     do not show the names
  -R, --table-right=COLUMNS  columns that line up on the right
  -H, --table-hide=COLUMNS   columns that are not shown
  -O, --table-order=COLUMNS  the order of the columns
  -l, --table-columns-limit=NUM  the last of NUM columns takes the rest
  -J, --json                 write JSON, with the names of -N
  -n, --table-name=NAME      the name of the table for -J
  -c, --output-width=WIDTH   use WIDTH columns of the terminal
  -x, --fillrows             fill lines before columns
  -L, --keep-empty-lines     do not leave out empty lines

COLUMNS are numbers or names, with commas between them; `-` stands for all
without a name.
";

const KNOWN: Known = Known {
    short: "c:dhH:Jl:Ln:N:o:O:R:s:tVxE:eT:W:",
    long: &[
        ("table", 't'),
        ("separator=", 's'),
        ("output-separator=", 'o'),
        ("table-columns=", 'N'),
        ("table-noheadings", 'd'),
        ("table-right=", 'R'),
        ("table-hide=", 'H'),
        ("table-order=", 'O'),
        ("table-columns-limit=", 'l'),
        ("json", 'J'),
        ("table-name=", 'n'),
        ("output-width=", 'c'),
        ("fillrows", 'x'),
        ("keep-empty-lines", 'L'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

#[derive(Default)]
struct Options {
    is_table: bool,
    separators: Option<String>,
    between: String,
    names: Vec<String>,
    hides_names: bool,
    order: Vec<String>,
    right: Vec<String>,
    hidden: Vec<String>,
    limit: Option<usize>,
    is_json: bool,
    table_name: String,
    width: usize,
    fills_rows: bool,
    keeps_empty: bool,
}

fn terminal_width() -> usize {
    if let Some(columns) = std::env::var("COLUMNS")
        .ok()
        .and_then(|text| text.parse().ok())
    {
        return columns;
    }
    // SAFETY: The structure has room for the answer.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        libc::ioctl(1, libc::TIOCGWINSZ, &mut size);
        size
    };
    if size.ws_col == 0 {
        80
    } else {
        usize::from(size.ws_col)
    }
}

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("column: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool, String> {
    let hint = |message: String| format!("{message}\nTry 'column --help' for more information.");
    let found = KNOWN.parse(args::all()).map_err(hint)?;
    let mut options = Options {
        between: String::from("  "),
        width: terminal_width(),
        table_name: String::from("table"),
        ..Options::default()
    };
    for (letter, value) in found.options {
        let text = String::from_utf8_lossy(&value.unwrap_or_default()).into_owned();
        let list = || text.split(',').map(str::to_owned).collect::<Vec<_>>();
        let number = |what: &str| {
            text.parse::<usize>()
                .map_err(|_| format!("invalid {what}: '{text}'"))
        };
        match letter {
            't' => options.is_table = true,
            's' => options.separators = Some(text),
            'o' => options.between = text,
            'N' => options.names = list(),
            'd' => options.hides_names = true,
            'R' => options.right.extend(list()),
            'H' => options.hidden.extend(list()),
            'O' => options.order = list(),
            'l' => options.limit = Some(number("columns limit argument")?),
            'J' => options.is_json = true,
            'n' => options.table_name = text,
            'c' if text == "unlimited" => options.width = usize::MAX,
            'c' => options.width = number("columns argument")?,
            'x' => options.fills_rows = true,
            'L' => options.keeps_empty = true,
            'h' => {
                print!("{HELP}");
                return Ok(true);
            }
            'V' => {
                println!("column (ristux) {}", env!("CARGO_PKG_VERSION"));
                return Ok(true);
            }
            _ => {}
        }
    }
    let mut data = Vec::new();
    let mut is_fine = true;
    let mut read = |name: &str, input: &mut dyn Read| {
        if let Err(err) = input.read_to_end(&mut data) {
            eprintln!("column: {name}: {}", describe(&err));
            is_fine = false;
        }
    };
    if found.rest.is_empty() {
        read("stdin", &mut io::stdin().lock());
    }
    for name in &found.rest {
        let shown = String::from_utf8_lossy(name).into_owned();
        match File::open(path(name)) {
            Ok(mut file) => read(&shown, &mut file),
            Err(err) => return Err(format!("{shown}: {}", describe(&err))),
        }
    }
    let text = String::from_utf8_lossy(&data);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| options.keeps_empty || !line.trim().is_empty())
        .collect();
    let mut out = BufWriter::new(io::stdout().lock());
    let result = match options.is_table || options.is_json {
        true => table(&mut out, &lines, &options),
        false => fill(&mut out, &lines, &options),
    };
    result
        .and_then(|()| out.flush())
        .map_err(|err| format!("write failed: {}", describe(&err)))?;
    Ok(is_fine)
}

/// Fills the screen with lines side by side.
fn fill(out: &mut impl Write, lines: &[&str], options: &Options) -> io::Result<()> {
    let widest = lines.iter().map(|line| width_of(line)).max().unwrap_or(0);
    // Columns begin at tabs.
    let width = (widest + 8) & !7;
    let columns = (options.width / width).max(1);
    if columns == 1 || widest >= options.width {
        return lines.iter().try_for_each(|line| writeln!(out, "{line}"));
    }
    let rows = lines.len().div_ceil(columns);
    for row in 0..rows {
        let items: Vec<&str> = match options.fills_rows {
            true => lines
                .iter()
                .skip(row * columns)
                .take(columns)
                .copied()
                .collect(),
            false => lines.iter().skip(row).step_by(rows).copied().collect(),
        };
        for (at, item) in items.iter().enumerate() {
            write!(out, "{item}")?;
            if at + 1 < items.len() {
                let gap = width - width_of(item);
                write!(out, "{}", "\t".repeat(gap.div_ceil(8)))?;
            }
        }
        writeln!(out)?;
    }
    Ok(())
}

fn words<'a>(line: &'a str, options: &Options) -> Vec<&'a str> {
    let limit = options.limit.unwrap_or(usize::MAX).max(1);
    match &options.separators {
        Some(separators) => line
            .splitn(limit, |char| separators.contains(char))
            .collect(),
        None => {
            let mut words = Vec::new();
            let mut rest = line.trim();
            while !rest.is_empty() {
                let end = match words.len() + 1 == limit {
                    true => rest.len(),
                    false => rest.find([' ', '\t']).unwrap_or(rest.len()),
                };
                words.push(&rest[..end]);
                rest = rest[end..].trim_start();
            }
            words
        }
    }
}

fn table(out: &mut impl Write, lines: &[&str], options: &Options) -> io::Result<()> {
    let mut rows: Vec<Vec<&str>> = lines.iter().map(|line| words(line, options)).collect();
    let count = rows
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(options.names.len());
    if options.is_json {
        return json(out, &rows, count, options);
    }
    if !options.names.is_empty() && !options.hides_names {
        rows.insert(0, options.names.iter().map(String::as_str).collect());
    }
    let is_among = |list: &[String], column: usize| {
        let name = options.names.get(column);
        let number = (column + 1).to_string();
        list.iter().any(|item| {
            *item == number || Some(item) == name || item == "-" && name.is_none() || item == "0"
        })
    };
    let mut columns: Vec<usize> = (0..count)
        .filter(|column| !is_among(&options.hidden, *column))
        .collect();
    // Columns that the order does not name follow after the others.
    columns.sort_by_key(|column| {
        let mut items = options.order.iter();
        items
            .position(|item| is_among(std::slice::from_ref(item), *column))
            .unwrap_or(usize::MAX)
    });
    let width = |column: usize| {
        rows.iter()
            .filter_map(|row| row.get(column))
            .map(|word| width_of(word))
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..count).map(width).collect();
    for row in &rows {
        let mut line = String::new();
        for (at, column) in columns.iter().enumerate() {
            let word = row.get(*column).copied().unwrap_or_default();
            let gap = " ".repeat(widths[*column] - width_of(word));
            let is_last = at + 1 == columns.len();
            match is_among(&options.right, *column) {
                true => line += &format!("{gap}{word}"),
                // There is no need for blanks at the end.
                false if is_last => line += word,
                false => line += &format!("{word}{gap}"),
            }
            if !is_last {
                line += &options.between;
            }
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

fn json(
    out: &mut impl Write,
    rows: &[Vec<&str>],
    count: usize,
    options: &Options,
) -> io::Result<()> {
    let quote = |text: &str| {
        let mut result = String::from("\"");
        for char in text.chars() {
            match char {
                '"' => result += "\\\"",
                '\\' => result += "\\\\",
                '\n' => result += "\\n",
                '\t' => result += "\\t",
                '\r' => result += "\\r",
                char if u32::from(char) < 32 => result += &format!("\\u{:04x}", u32::from(char)),
                char => result.push(char),
            }
        }
        result + "\""
    };
    let row = |row: &Vec<&str>| {
        let fields = (0..count).map(|at| {
            let name = options
                .names
                .get(at)
                .cloned()
                .unwrap_or_else(|| (at + 1).to_string());
            let value = row
                .get(at)
                .map_or_else(|| String::from("null"), |word| quote(word));
            format!("         {}: {value}", quote(&name.to_lowercase()))
        });
        format!("{{\n{}\n      }}", fields.collect::<Vec<_>>().join(",\n"))
    };
    let rows: Vec<String> = rows.iter().map(row).collect();
    writeln!(
        out,
        "{{\n   {}: [\n      {}\n   ]\n}}",
        quote(&options.table_name),
        rows.join(",")
    )
}
