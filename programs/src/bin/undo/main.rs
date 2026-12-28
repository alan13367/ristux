//! Takes back what was done in a directory, by whichever programs.
//!
//! `undo run` and `undo start` make a restore point. From then on, the kernel keeps the old version of
//! everything that changes, until a program has ended. `undo` compares and puts it back, and makes a
//! restore point for that, too.

mod compare;
mod store;

use std::{
    env,
    io::{self, IsTerminal, Write},
    os::unix::process::CommandExt,
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
};

use ristux_programs::{
    args,
    changes::shown,
    dates, describe,
    holder::{Owner, Side, be_alone, fork_twice},
    path,
};

use compare::Comparison;
use store::{Active, Point};

type Result<T> = std::result::Result<T, String>;

const FAILED: u8 = 125;
/// How many changes a question shows.
const MOST_SHOWN: usize = 20;

const HELP: &str = "\
Usage: undo [OPTION]... [PATH]...
       undo run [OPTION]... COMMAND [ARGUMENT]...
       undo start [OPTION]... [DIRECTORY]
       undo list | show | drop
Take back what was done in a directory since a restore point.

  undo [PATH]...    put everything back as it was before the last command that ran with
                      'undo run', such as an agent, or only these files and directories.
                      Doing it once more takes that back.
  undo show [PATH]...
                    list the changes: A is new, M modified, D deleted, and R moved
  undo list         list the restore points for this directory
  undo drop NUMBER...
                    remove restore points, and with them the old versions
  undo run COMMAND  make a restore point for the working directory, and run a command.
                      It is there until the command ends, also for changes by others.
  undo start        only make a restore point, for the program that has started this one

  -n, --number=NUMBER  another restore point than the last one
  -y, --yes            do not ask
  -f, --force          also undo what has changed again later
  -d, --diff           with 'show': how the contents of files have changed
  -C, --directory=DIRECTORY
                       with 'run': for this directory instead of the working directory
  -w, --with=PROCESS   with 'start': until this process ends
      --if-possible    with 'run' and 'start': go on without a restore point if the volume
                         cannot have one
      --help           display this help and exit

Old versions are kept in ~/.local/state/undo for two weeks, or less if there is little space. A
restore point is for files on its own volume. It has no old contents of files over 256 MiB that
were written to, and no changes by programs that had opened a file for writing before. In the home
directory, it is not for hidden directories, which belong to programs.
";

const KNOWN: args::Known = args::Known {
    short: "n:yfdC:w:ph",
    long: &[
        ("number=", 'n'),
        ("yes", 'y'),
        ("force", 'f'),
        ("diff", 'd'),
        ("directory=", 'C'),
        ("with=", 'w'),
        ("if-possible", 'p'),
        ("help", 'h'),
    ],
    stops_early: false,
};

const KNOWN_FOR_RUN: args::Known = args::Known {
    stops_early: true,
    ..KNOWN
};

fn main() -> ExitCode {
    let mut args = args::all();
    let words: [&[u8]; 5] = [b"run", b"start", b"list", b"show", b"drop"];
    let word = args.first().filter(|first| words.contains(&&***first));
    let word = word.map_or("", |word| str::from_utf8(word).unwrap_or_default());
    let word = word.to_string();
    if !word.is_empty() {
        args.remove(0);
    }
    let result = act(&word, args);
    result.unwrap_or_else(|err| {
        eprintln!("undo: {err}");
        match &*word {
            "run" => ExitCode::from(FAILED),
            _ => ExitCode::FAILURE,
        }
    })
}

fn act(word: &str, args: Vec<Vec<u8>>) -> Result<ExitCode> {
    let known = if word == "run" { KNOWN_FOR_RUN } else { KNOWN };
    let found = known.parse(args)?;
    if found.has('h') {
        print!("{HELP}");
        return Ok(ExitCode::SUCCESS);
    }
    let allowed = match word {
        "run" => "Cp",
        "start" => "wp",
        "list" | "drop" => "",
        "show" => "nd",
        _ => "nyf",
    };
    if found
        .options
        .iter()
        .any(|(letter, _)| !allowed.contains(*letter))
    {
        let name = if word.is_empty() { "undo" } else { word };
        return Err(format!("'{name}' does not have one of these options"));
    }
    match word {
        "run" => run(&found),
        "start" => start(&found),
        "list" => list(),
        "drop" => remove(&found.rest),
        "show" => show(&found),
        _ => undo(&found),
    }
}

fn here() -> Result<PathBuf> {
    env::current_dir().map_err(|err| format!("the working directory: {}", describe(&err)))
}

/// What is really there, whatever links lead to it.
fn real(place: &Path) -> Result<PathBuf> {
    place
        .canonicalize()
        .map_err(|err| format!("{}: {}", place.display(), describe(&err)))
}

// Making restore points

/// Makes a restore point and leaves a process that holds it.
fn hold(dir: &Path, title: String, owner: Owner, may_fail: bool) -> Result<Option<u32>> {
    let active = match Point::start(dir, title) {
        Err(err) if may_fail => {
            eprintln!("undo: going on without a restore point: {err}");
            return Ok(None);
        }
        result => result?,
    };
    match fork_twice().map_err(|err| describe(&err))? {
        Side::Holder => {
            be_alone();
            stay(active, &owner);
            std::process::exit(0);
        }
        Side::Command => {
            let number = active.point.number;
            // The holder has both descriptors, too, so nothing ends now.
            drop(active);
            Ok(Some(number))
        }
    }
}

fn stay(active: Active, owner: &Owner) {
    owner.wait();
    // Nobody is left who could be told.
    let _ = active.end();
}

fn run(found: &args::Found) -> Result<ExitCode> {
    let [program, words @ ..] = &found.rest[..] else {
        return Err("which command?".into());
    };
    let dir = match found.value('C') {
        Some(dir) => real(&path(dir))?,
        None => real(&here()?)?,
    };
    let title: Vec<_> = found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word))
        .collect();
    let owner = Owner::find(std::process::id()).ok_or("no such process")?;
    let number = hold(&dir, title.join(" "), owner, found.has('p'))?;
    let mut command = Command::new(path(program));
    command.args(words.iter().map(|word| path(word)));
    if let Some(number) = number {
        command.env("RESTORE_POINT", number.to_string());
    }
    // This process becomes the command, so signals and the terminal are as without it.
    let err = command.exec();
    eprintln!("undo: {}: {}", path(program).display(), describe(&err));
    let is_missing = err.kind() == io::ErrorKind::NotFound;
    Ok(ExitCode::from(if is_missing { 127 } else { 126 }))
}

fn start(found: &args::Found) -> Result<ExitCode> {
    let dir = match &found.rest[..] {
        [] => real(&here()?)?,
        [dir] => real(&path(dir))?,
        _ => return Err("only one directory at a time".into()),
    };
    let pid = match found.value('w') {
        Some(pid) => number(pid)?,
        // SAFETY: It has no arguments, and always succeeds.
        None => unsafe { libc::getppid() }.unsigned_abs(),
    };
    if pid <= 1 {
        return Err("this needs a process that ends".into());
    }
    let owner = Owner::find(pid).ok_or_else(|| format!("there is no process {pid}"))?;
    let title = owner.title();
    if let Some(number) = hold(&dir, title, owner, found.has('p'))? {
        println!("{number}");
    }
    Ok(ExitCode::SUCCESS)
}

fn number(text: &[u8]) -> Result<u32> {
    let text = String::from_utf8_lossy(text);
    text.parse()
        .map_err(|_| format!("'{text}' is not a number"))
}

// Looking at them

fn list() -> Result<ExitCode> {
    let here = real(&here()?)?;
    for point in store::all(&here)? {
        let parts = dates::parts(point.made, false);
        let time = dates::format(b"%Y-%m-%d %H:%M", point.made, &parts);
        let place = if point.path == here {
            String::new()
        } else {
            format!(" in {}", point.path.display())
        };
        if !here.starts_with(&point.path) {
            continue;
        }
        let state = if point.is_active { " (active)" } else { "" };
        let time = String::from_utf8_lossy(&time);
        println!("{}\t{time}\t{}{place}{state}", point.number, point.title);
    }
    Ok(ExitCode::SUCCESS)
}

/// The restore point that is meant, and which paths in its directory.
fn choose(found: &args::Found) -> Result<(Point, Vec<PathBuf>)> {
    let here = real(&here()?)?;
    let mut points = store::all(&here)?;
    points.retain(|point| here.starts_with(&point.path));
    let point = match found.value('n') {
        Some(text) => {
            let wanted = number(text)?;
            let point = points.into_iter().find(|point| point.number == wanted);
            point.ok_or_else(|| format!("there is no restore point {wanted} for this directory"))?
        }
        None => points
            .into_iter()
            .rev()
            .find(|point| !point.is_empty())
            .ok_or("nothing has changed here since a restore point")?,
    };
    let mut wanted = Vec::new();
    for word in &found.rest {
        let place = plain(&here.join(path(word)));
        let inside = place
            .strip_prefix(&point.path)
            .map_err(|_| format!("{} is not in {}", place.display(), point.path.display()))?;
        wanted.push(inside.to_path_buf());
    }
    Ok((point, wanted))
}

/// Without `.` and `..`, also if nothing is there any more.
fn plain(place: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in place.components() {
        match part {
            Component::ParentDir => drop(plain.pop()),
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    plain
}

fn show(found: &args::Found) -> Result<ExitCode> {
    let (point, wanted) = choose(found)?;
    let mut comparison = Comparison::new(&point)?;
    comparison.select(&wanted);
    for change in comparison.shown() {
        match found.has('d') {
            true => comparison.show_difference(change)?,
            false => println!("{}", comparison.line(change)),
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn remove(numbers: &[Vec<u8>]) -> Result<ExitCode> {
    if numbers.is_empty() {
        return Err("which restore point?".into());
    }
    let points = store::all(&real(&here()?)?)?;
    for text in numbers {
        let wanted = number(text)?;
        let point = points.iter().find(|point| point.number == wanted);
        let point = point.ok_or_else(|| format!("there is no restore point {wanted}"))?;
        point.delete()?;
    }
    Ok(ExitCode::SUCCESS)
}

// Undoing

fn undo(found: &args::Found) -> Result<ExitCode> {
    let (point, wanted) = choose(found)?;
    let mut comparison = Comparison::new(&point)?;
    comparison.select(&wanted);
    let changes: Vec<_> = comparison.shown().collect();
    if changes.is_empty() {
        println!("Nothing is different.");
        return Ok(ExitCode::SUCCESS);
    }
    let later: Vec<_> = changes.iter().filter(|change| change.is_later).collect();
    if !later.is_empty() && !found.has('f') {
        for change in later {
            eprintln!("{}", comparison.line(change));
        }
        return Err("nothing was undone; use --force to undo these, too".into());
    }
    if !found.has('y') && !ask(&point, &comparison)? {
        return Ok(ExitCode::FAILURE);
    }
    let title = format!("undo of {}", point.number);
    let active = Point::start(&point.path, title)?;
    let result = comparison.undo();
    let made = active.end();
    result?;
    let lost = changes.iter().filter(|change| change.is_lost).count();
    println!(
        "{} undone{}.",
        count(changes.len() - lost),
        match made? {
            Some(_) => "; 'undo' takes that back",
            None => "",
        }
    );
    match lost {
        0 => Ok(ExitCode::SUCCESS),
        _ => Err(format!("{} could not be undone", count(lost))),
    }
}

fn count(number: usize) -> String {
    match number {
        1 => "1 change".into(),
        number => format!("{number} changes"),
    }
}

fn ask(point: &Point, comparison: &Comparison) -> Result<bool> {
    let input = io::stdin();
    if !input.is_terminal() {
        return Err("this needs --yes without a terminal; 'undo show' lists the changes".into());
    }
    let changes: Vec<_> = comparison.shown().collect();
    println!(
        "Since '{}' in {}:",
        point.title,
        shown(&point.path).display()
    );
    for change in changes.iter().take(MOST_SHOWN) {
        println!("  {}", comparison.line(change));
    }
    if changes.len() > MOST_SHOWN {
        println!("  and {} more", changes.len() - MOST_SHOWN);
    }
    print!("Undo {}? [y/N] ", count(changes.len()));
    let mut answer = String::new();
    io::stdout()
        .flush()
        .and_then(|()| input.read_line(&mut answer))
        .map_err(|err| describe(&err))?;
    let answer = answer.trim().to_lowercase();
    Ok(matches!(&*answer, "y" | "yes"))
}
