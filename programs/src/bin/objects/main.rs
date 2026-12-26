//! Tools for objects, programs, and libraries, which are one program with several names.

mod change;
mod dump;
mod elf;
mod lines;
mod names;
mod nm;
mod readelf;
mod relocations;

use std::{
    env, fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use ristux_programs::{
    args::{self, Found, Known},
    describe, end_with_reader, path,
};

/// What a command gives: its exit status, or a message and the status that goes with it.
pub type Outcome = Result<u8, (u8, String)>;

const COMMANDS: &[(&str, fn() -> Outcome)] = &[
    ("addr2line", lines::addr2line),
    ("c++filt", filt),
    ("ldd", ldd),
    ("nm", nm::nm),
    ("objcopy", change::objcopy),
    ("objdump", dump::objdump),
    ("ranlib", ranlib),
    ("readelf", readelf::readelf),
    ("size", nm::size),
    ("strip", change::strip),
];

/// Reads the options, and answers `--help` and `--version`.
pub fn options(known: &Known, name: &str, help: &str) -> Result<Option<Found>, (u8, String)> {
    let found = known.parse(args::all());
    let found = found.map_err(|err| (1, format!("{err}\nTry '{name} --help' for more.")))?;
    if found.has('\u{1}') {
        print!("{help}");
        return Ok(None);
    }
    if found.has('\u{2}') {
        println!("{name} (ristux) {}", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    Ok(Some(found))
}

fn main() -> ExitCode {
    end_with_reader();
    let called = env::args_os()
        .next()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let called = called.rsplit('/').next().unwrap_or_default();
    // Names such as `x86_64-linux-gnu-nm` are fine, too.
    let found = COMMANDS.iter().find(|(name, _)| {
        called
            .strip_suffix(name)
            .is_some_and(|it| it.is_empty() || it.ends_with('-'))
    });
    let Some((name, run)) = found else {
        let names: Vec<&str> = COMMANDS.iter().map(|it| it.0).collect();
        eprintln!(
            "This program has to be called as one of: {}",
            names.join(" ")
        );
        return ExitCode::FAILURE;
    };
    match run() {
        Ok(status) => ExitCode::from(status),
        Err((status, message)) => {
            eprintln!("{name}: {message}");
            ExitCode::from(status)
        }
    }
}

fn ranlib() -> Outcome {
    let mut files = args::all();
    files.retain(|it| !it.starts_with(b"-") || it == b"--help");
    if files.is_empty() || files[0] == b"--help" {
        println!("Usage: ranlib ARCHIVE...\nMake a new index for archives, the same as `ar s`.");
        return Ok(u8::from(files.is_empty()));
    }
    for file in &files {
        let status = Command::new("ar").arg("s").arg(path(file)).status();
        let status = status.map_err(|err| (1, format!("ar: {}", describe(&err))))?;
        if !status.success() {
            return Ok(1);
        }
    }
    Ok(0)
}

const FILT_HELP: &str = "\
Usage: c++filt [OPTION]... [NAME]...
Show names of functions in C++ and Rust as they are in the source. Without NAME, change them in the
standard input.
";

const FILT: Known = Known {
    short: "_nips:trh",
    long: &[
        ("no-verbose", 'i'),
        ("no-params", 'p'),
        ("types", 't'),
        ("format=", 's'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

fn filt() -> Outcome {
    let Some(found) = options(&FILT, "c++filt", FILT_HELP)? else {
        return Ok(0);
    };
    for name in &found.rest {
        println!("{}", names::shown(&String::from_utf8_lossy(name), true));
    }
    if found.rest.is_empty() {
        for line in io::stdin().lock().split(b'\n').map_while(Result::ok) {
            println!("{}", names::in_text(&String::from_utf8_lossy(&line)));
        }
    }
    Ok(0)
}

const LDD_HELP: &str = "\
Usage: ldd [OPTION]... FILE...
Show the libraries that programs need, and where they are. Nothing of the program runs for that.
Programs of Ristux itself need none.

  -v, --verbose  also the versions that they have to have
  -d, -r, -u     accepted
";

const LDD: Known = Known {
    short: "vdruh",
    long: &[
        ("verbose", 'v'),
        ("data-relocs", 'd'),
        ("function-relocs", 'r'),
        ("unused", 'u'),
        ("help", '\u{1}'),
        ("version", '\u{2}'),
    ],
    stops_early: false,
};

/// A library, and where it is.
struct Library {
    name: String,
    place: Option<PathBuf>,
}

/// The values of all entries with a kind, as texts.
fn dynamic_texts(elf: &elf::Elf, kind: u64) -> Vec<String> {
    let names = elf.dynamic_names();
    let entries = elf.dynamic().into_iter().filter(|it| it.0 == kind);
    entries.map(|it| elf::text(names, it.1)).collect()
}

fn ldd() -> Outcome {
    let Some(found) = options(&LDD, "ldd", LDD_HELP)? else {
        return Ok(0);
    };
    if found.rest.is_empty() {
        let text = "missing file arguments\nTry `ldd --help' for more information.";
        return Err((1, text.into()));
    }
    let mut status = 0;
    for name in &found.rest {
        let shown = String::from_utf8_lossy(name);
        if found.rest.len() > 1 {
            println!("{shown}:");
        }
        let place = path(name);
        let data = match fs::read(&place) {
            Ok(data) => data,
            Err(err) => {
                let start = if shown.contains('/') { "" } else { "./" };
                eprintln!("ldd: {start}{shown}: {}", describe(&err));
                status = 1;
                continue;
            }
        };
        let elf = elf::Elf::parse(&data);
        let Some(elf) = elf.filter(|it| matches!(it.kind, elf::EXEC | elf::DYN)) else {
            println!("\tnot a dynamic executable");
            status = 1;
            continue;
        };
        if elf.dynamic().is_empty() {
            println!("\tnot a dynamic executable");
            status = 1;
            continue;
        }
        let interpreter = elf.interpreter();
        let libraries = libraries(&place, &elf, interpreter.as_deref());
        if libraries.is_empty() && interpreter.is_none() {
            println!("\tstatically linked");
            continue;
        }
        for library in &libraries {
            match &library.place {
                Some(place) if *place == Path::new(&library.name) => {
                    println!("\t{}", library.name);
                }
                Some(place) => println!("\t{} => {}", library.name, place.display()),
                None => {
                    println!("\t{} => not found", library.name);
                }
            }
        }
        if let Some(interpreter) = &interpreter {
            println!("\t{interpreter}");
        }
        if found.has('v') {
            println!("\n\tVersion information:\n\t{shown}:");
            for (file, versions) in elf.needed_versions() {
                let place = libraries.iter().find(|it| it.name == file);
                let place = place.and_then(|it| it.place.as_ref());
                let place = place.map_or("not found".into(), |it| it.display().to_string());
                for (_, version, ..) in versions {
                    println!("\t\t{file} ({version}) => {place}");
                }
            }
        }
    }
    Ok(status)
}

/// Finds the libraries of a program in the order in which the loader does.
fn libraries(program: &Path, elf: &elf::Elf, interpreter: Option<&str>) -> Vec<Library> {
    const RPATH: u64 = 15;
    const RUNPATH: u64 = 29;
    const NEEDED: u64 = 1;

    // Programs for Linux can be in a system of their own, whose loader tells where that is.
    let root = program.ancestors().find(|root| {
        let inside = interpreter.map(|it| root.join(it.trim_start_matches('/')));
        inside.is_some_and(|it| it.exists())
    });
    let root = root.unwrap_or(Path::new("/")).to_owned();
    let mut usual = Vec::new();
    for listed in env::var("LD_LIBRARY_PATH")
        .iter()
        .flat_map(|it| it.split(':'))
    {
        if !listed.is_empty() {
            usual.push(PathBuf::from(listed));
        }
    }
    for base in ["lib", "usr/lib", "usr/local/lib", "lib64", "usr/lib64"] {
        let base = root.join(base);
        let inside = fs::read_dir(&base).into_iter().flatten().flatten();
        let inside = inside.filter(|it| it.file_name().to_string_lossy().contains("-linux-"));
        let inside: Vec<PathBuf> = inside.map(|it| it.path()).collect();
        usual.push(base);
        usual.extend(inside);
    }
    let mut found: Vec<Library> = Vec::new();
    let own = dynamic_texts(elf, NEEDED);
    let paths = |place: &Path, elf: &elf::Elf| {
        let texts = [dynamic_texts(elf, RUNPATH), dynamic_texts(elf, RPATH)].concat();
        let origin = place.canonicalize().unwrap_or(place.to_owned());
        let origin = origin
            .parent()
            .unwrap_or(Path::new("/"))
            .display()
            .to_string();
        let all = texts
            .iter()
            .flat_map(|it| it.split(':'))
            .filter(|it| !it.is_empty());
        all.map(|it| {
            it.replace("$ORIGIN", &origin)
                .replace("${ORIGIN}", &origin)
                .into()
        })
        .collect::<Vec<PathBuf>>()
    };
    let mut waiting: std::collections::VecDeque<_> = [(own, paths(program, elf))].into();
    while let Some((names, own)) = waiting.pop_front() {
        for name in names {
            // The loader itself is shown at the end.
            let is_loader = interpreter.is_some_and(|it| it.ends_with(&format!("/{name}")));
            if is_loader || found.iter().any(|it| it.name == name) {
                continue;
            }
            let place = match name.contains('/') {
                true => Some(PathBuf::from(&name)).filter(|it| it.exists()),
                false => {
                    let mut all = own.iter().chain(&usual).map(|it| it.join(&name));
                    all.find(|it| it.is_file())
                }
            };
            if let Some(place) = &place
                && let Ok(data) = fs::read(place)
                && let Some(elf) = elf::Elf::parse(&data)
            {
                waiting.push_back((dynamic_texts(&elf, NEEDED), paths(place, &elf)));
            }
            found.push(Library { name, place });
        }
    }
    found
}
