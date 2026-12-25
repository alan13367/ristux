//! Shows, checks, adds, and renews the packages of the system. `docs/updates.md` has the design.

mod archive;
mod change;
mod server;
mod store;
mod watch;

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, path,
};
use serde_json::json;

use server::Offer;
use store::{Package, System, order};

const KNOWN: Known = Known {
    short: "yh",
    long: &[
        ("yes", 'y'),
        ("help", 'h'),
        ("json", 'j'),
        ("key=", 'k'),
        ("from=", 'f'),
        ("date=", 'd'),
        ("output=", 'o'),
    ],
    stops_early: false,
};

const HELP: &str = "\
Usage: pkg COMMAND [OPTION]... [NAME]...
Show, check, add, and renew the packages of the system.

  list [--json]     all packages that are installed
  info NAME...      what is known about them
  files NAME...     which files they have
  deps NAME...      which packages they need
  owner PATH...     which package a file belongs to
  verify [NAME]...  find files that have changed or are missing
  search [WORD]     packages that can be added

  update            ask the server what is new, and change nothing
  check             also ask about programs for Linux, and remind people. A service does this
                    once a day.
  upgrade           get the new version of the system; it starts with the next restart
  install NAME...   add packages
  remove NAME...    remove packages that were added
  versions          the versions of the system that are here
  rollback          go back to the version before, with the next restart
  clean             remove versions that are not needed

  -y, --yes         do not ask

A new version of the system is a directory beside the old one. If it does not start, the
computer goes back to the old one by itself. Your files stay, and also settings in /etc
that you have changed. The server is in /etc/ristux/updates.conf, and 'man updates' says
how all of this works.

For those who make packages:
  key FILE          make a secret key, and print the public one
  release --key=FILE --from=DIR --output=DIR [--date=DATE] [EXTRA.json]...
                    make the files for a server of what 'make packages' has written.
                    With several keys, each of them signs the list.
";

type Result<T> = std::result::Result<T, String>;

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("pkg: {err}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Default)]
struct Wanted {
    is_sure: bool,
    is_json: bool,
    keys: Vec<PathBuf>,
    from: Option<PathBuf>,
    output: Option<PathBuf>,
    date: String,
    words: Vec<String>,
}

fn run() -> Result<bool> {
    let found = KNOWN.parse(args::all())?;
    let mut wanted = Wanted::default();
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        match letter {
            'y' => wanted.is_sure = true,
            'j' => wanted.is_json = true,
            'k' => wanted.keys.push(path(&value)),
            'f' => wanted.from = Some(path(&value)),
            'o' => wanted.output = Some(path(&value)),
            'd' => wanted.date = String::from_utf8_lossy(&value).into_owned(),
            _ => {
                print!("{HELP}");
                return Ok(true);
            }
        }
    }
    let words = found.rest.iter();
    wanted.words = words
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect();
    if wanted.words.is_empty() {
        eprint!("{HELP}");
        return Ok(false);
    }
    let command = wanted.words.remove(0);
    let is_alone = matches!(
        &*command,
        "list"
            | "update"
            | "upgrade"
            | "versions"
            | "rollback"
            | "clean"
            | "confirm"
            | "check"
            | "watch"
    );
    let needs_name = matches!(
        &*command,
        "info" | "files" | "deps" | "owner" | "install" | "remove" | "start" | "key"
    );
    if is_alone && !wanted.words.is_empty() {
        return Err(format!("'{command}' takes no names"));
    }
    if needs_name && wanted.words.is_empty() {
        return Err(format!("'{command}' needs a name"));
    }
    let done = |result: Result<()>| result.map(|()| true);
    match &*command {
        "help" => {
            print!("{HELP}");
            Ok(true)
        }
        "list" => done(list(wanted.is_json)),
        "info" => for_each(&wanted.words, info),
        "files" => for_each(&wanted.words, |system, package| {
            for path in package.paths() {
                println!("{}", usual_path(&system.version, path));
            }
        }),
        "deps" => for_each(&wanted.words, |_, package| {
            for name in &package.needs {
                println!("{name}");
            }
        }),
        "owner" => owner(&wanted.words),
        "verify" => verify(&wanted.words),
        "search" => done(search(&wanted.words)),
        "versions" => done(versions()),
        "update" => done(as_root(&command, update)),
        "upgrade" => done(as_root(&command, || upgrade(wanted.is_sure))),
        "install" => done(as_root(&command, || install(&wanted.words, wanted.is_sure))),
        "remove" => done(as_root(&command, || remove(&wanted.words))),
        "rollback" => done(as_root(&command, || rollback(wanted.is_sure))),
        "clean" => done(as_root(&command, || {
            change::clean(None);
            server::forget_downloads();
            Ok(())
        })),
        "check" => done(as_root(&command, watch::check)),
        // A service.
        "watch" => done(watch::watch(|| as_root("watch", watch::check))),
        // `init` calls these two.
        "start" => done(as_root(&command, || change::start(&wanted.words[0]))),
        "confirm" => done(as_root(&command, change::confirm)),
        "key" => done(server::make_key(Path::new(&wanted.words[0]))),
        "release" => done(release(&wanted)),
        _ => Err(format!("there is no command '{command}'. Try 'pkg --help'")),
    }
}

/// Runs something that changes the system, but never two at once.
fn as_root(command: &str, work: impl FnOnce() -> Result<()>) -> Result<()> {
    // SAFETY: this has no arguments and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return Err(format!("only root can do this. Try 'sudo pkg {command}'"));
    }
    server::make_dir(server::STATE)?;
    let place = Path::new(server::STATE).join("lock");
    let failed = |err| format!("{}: {}", place.display(), describe(&err));
    let lock = File::create(&place).map_err(failed)?;
    if lock.try_lock().is_err() {
        println!("Waiting for another pkg");
        lock.lock().map_err(failed)?;
    }
    work()
}

fn system() -> Result<System> {
    System::load(&System::current()?)
}

/// Where people see a file of the system.
fn usual_path(version: &str, path: &str) -> String {
    match path.split('/').next() {
        Some("boot") => format!("{}/{version}/{path}", store::SYSTEM),
        _ => format!("/{path}"),
    }
}

/// Does something with each package that is named. Returns whether all are there.
fn for_each(names: &[String], work: impl Fn(&System, &Package)) -> Result<bool> {
    let system = system()?;
    let mut are_all = true;
    for name in names {
        match system.packages.get(name) {
            Some(package) => work(&system, package),
            None => {
                eprintln!("pkg: {name} is not installed");
                are_all = false;
            }
        }
    }
    Ok(are_all)
}

fn list(is_json: bool) -> Result<()> {
    let system = system()?;
    let packages = system.packages.values();
    if is_json {
        let short = |package: &Package| {
            Package {
                files: Vec::new(),
                ..package.clone()
            }
            .to_json()
        };
        println!("{:#}", json!(packages.map(short).collect::<Vec<_>>()));
        return Ok(());
    }
    for package in packages {
        println!("{} {}", package.name, package.version);
    }
    Ok(())
}

/// As people read it.
fn size(bytes: u64) -> String {
    match bytes {
        0..10_000 => format!("{bytes} bytes"),
        10_000..10_000_000 => format!("{} KB", bytes / 1000),
        _ => format!("{} MB", bytes / 1_000_000),
    }
}

fn info(_: &System, package: &Package) {
    println!("name: {}\nversion: {}", package.name, package.version);
    if !package.about.is_empty() {
        println!("about: {}", package.about);
    }
    println!("size: {}", size(package.size));
    println!("files: {}", package.files.len());
    if !package.needs.is_empty() {
        println!("needs: {}", package.needs.join(" "));
    }
    let origin = if package.is_extra {
        "was added"
    } else {
        "belongs to the system"
    };
    println!("origin: {origin}");
}

fn owner(paths: &[String]) -> Result<bool> {
    let system = system()?;
    let dir = System::dir(&system.version);
    let mut are_all = true;
    for path in paths {
        // The directory, not the file, because that can be a link.
        let place = Path::new(path);
        let above = place.parent().filter(|above| !above.as_os_str().is_empty());
        let above = fs::canonicalize(above.unwrap_or(Path::new("."))).unwrap_or_default();
        let place = above.join(place.file_name().unwrap_or_default());
        let inside = place
            .strip_prefix(&dir)
            .or_else(|_| place.strip_prefix("/"));
        let inside = inside.unwrap_or(&place).to_string_lossy().into_owned();
        let is_owner = |package: &&Package| package.paths().any(|path| path == inside);
        match system.packages.values().find(is_owner) {
            Some(package) => println!("{}", package.name),
            None => {
                eprintln!("pkg: {path} belongs to no package");
                are_all = false;
            }
        }
    }
    Ok(are_all)
}

fn verify(names: &[String]) -> Result<bool> {
    let system = system()?;
    let dir = System::dir(&system.version);
    let mut is_right = true;
    if let Some(name) = names
        .iter()
        .find(|name| !system.packages.contains_key(*name))
    {
        return Err(format!("{name} is not installed"));
    }
    let is_wanted = |name: &String| names.is_empty() || names.contains(name);
    for (name, package) in system.packages.iter().filter(|(name, _)| is_wanted(name)) {
        let mut wrong = 0;
        for line in &package.files {
            let Some((_, path)) = store::parse(line) else {
                return Err(format!("the list of files of {name} is damaged"));
            };
            let what = match store::line_of(&dir, path) {
                Ok(now) if now == *line => continue,
                Ok(_) => "has changed".to_owned(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => "is missing".to_owned(),
                Err(err) => describe(&err),
            };
            println!("{}: {what}", usual_path(&system.version, path));
            wrong += 1;
        }
        // The list itself could have been changed as well.
        if wrong == 0 && store::content(&package.files) != package.content {
            println!("{name}: the list of its files has changed");
            wrong += 1;
        }
        match wrong {
            0 => println!("{name}: all {} files are right", package.files.len()),
            _ => is_right = false,
        }
    }
    Ok(is_right)
}

fn search(words: &[String]) -> Result<()> {
    let offer =
        Offer::known().ok_or("nothing is known about the server yet. Try 'sudo pkg update'")?;
    let system = system()?;
    let has_all = |package: &Package| {
        let text = format!("{} {}", package.name, package.about).to_lowercase();
        words.iter().all(|word| text.contains(&word.to_lowercase()))
    };
    for (package, source) in offer.packages.values() {
        if !package.is_extra || !has_all(package) {
            continue;
        }
        let state = match system.packages.contains_key(&package.name) {
            true => "installed".to_owned(),
            false => size(source.size),
        };
        println!(
            "{} {} ({state})  {}",
            package.name, package.version, package.about
        );
    }
    Ok(())
}

fn versions() -> Result<()> {
    let current = System::current()?;
    let tried = change::tried();
    for version in System::all() {
        let mark = if version == current {
            "  runs now"
        } else if tried.as_ref() == Some(&version) {
            "  starts next"
        } else {
            ""
        };
        println!("{version}{mark}");
    }
    Ok(())
}

fn ask(question: &str, is_sure: bool) -> Result<()> {
    if is_sure {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        return Err("nobody can answer here; use --yes".into());
    }
    print!("{question} [Y/n] ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().lock().read_line(&mut answer);
    match answer.trim().to_lowercase().as_str() {
        "" if answer.ends_with('\n') => Ok(()),
        "y" | "yes" => Ok(()),
        _ => Err("nothing was changed".into()),
    }
}

/// Packages that somebody has added and for which there are newer ones.
fn old_extras(system: &System, offer: &Offer) -> Vec<String> {
    let own = system.packages.values().filter(|package| package.is_extra);
    own.filter(|own| {
        let offered = offer.packages.get(&own.name);
        offered.is_some_and(|(new, _)| new.is_extra && new.content != own.content)
    })
    .map(|package| package.name.clone())
    .collect()
}

fn update() -> Result<()> {
    println!("{}", news(&system()?, &Offer::get()?).0);
    Ok(())
}

/// What an offer has, and whether that is something new.
fn news(system: &System, offer: &Offer) -> (String, bool) {
    if order(&offer.version) > order(&system.version) {
        let plan = change::plan(system, offer);
        let text = format!(
            "Ristux {} is available, and this is {}. 'sudo pkg upgrade' gets it ({}).",
            offer.version,
            system.version,
            size(plan.download)
        );
        return (text, true);
    }
    match &old_extras(system, offer)[..] {
        [] => (
            format!("Ristux {} is the newest version.", system.version),
            false,
        ),
        names => (
            format!(
                "There are new versions of {}. 'sudo pkg upgrade' gets them.",
                names.join(", ")
            ),
            true,
        ),
    }
}

fn upgrade(is_sure: bool) -> Result<()> {
    let mut system = system()?;
    let offer = Offer::get()?;
    if order(&offer.version) <= order(&system.version) {
        let names = old_extras(&system, &offer);
        if names.is_empty() {
            println!("Ristux {} is the newest version.", system.version);
            return Ok(());
        }
        return add(&mut system, &offer, names, is_sure);
    }
    if change::tried().as_ref() == Some(&offer.version) {
        println!(
            "Ristux {} is already here. Restart the computer to use it.",
            offer.version
        );
        return Ok(());
    }
    let plan = change::plan(&system, &offer);
    println!("Ristux {} -> {}", system.version, offer.version);
    for name in &plan.fetched {
        let new = &plan.new.packages[name].version;
        match system.packages.get(name).map(|old| &old.version) {
            None => println!("  {name} {new} is new"),
            Some(old) if old == new => println!("  {name} {new} has changed"),
            Some(old) => println!("  {name} {old} -> {new}"),
        }
    }
    for name in &plan.removed {
        println!("  {name} goes away");
    }
    ask(&format!("Get {}?", size(plan.download)), is_sure)?;
    change::build(&system, plan, &offer)?;
    change::choose(&offer.version)
}

fn install(names: &[String], is_sure: bool) -> Result<()> {
    let mut system = system()?;
    let offer = Offer::get()?;
    let mut wanted = Vec::new();
    let mut open: Vec<String> = names.iter().rev().cloned().collect();
    let mut seen = BTreeSet::new();
    while let Some(name) = open.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let known = offer.packages.get(&name);
        let own = system.packages.get(&name);
        match (known, own) {
            (Some((new, _)), Some(own)) if new.is_extra && new.content != own.content => {}
            (_, Some(own)) => {
                if names.contains(&name) {
                    println!("{name} {} is already installed", own.version);
                }
                continue;
            }
            (Some((new, _)), None) if new.is_extra => {}
            (Some(_), None) => {
                return Err(format!(
                    "{name} comes with Ristux {}. Try 'sudo pkg upgrade'",
                    offer.version
                ));
            }
            (None, None) => return Err(format!("the server has no package {name}")),
        }
        open.extend(offer.packages[&name].0.needs.iter().cloned());
        wanted.push(name);
    }
    // What others need comes first.
    wanted.reverse();
    add(&mut system, &offer, wanted, is_sure)
}

fn add(system: &mut System, offer: &Offer, names: Vec<String>, is_sure: bool) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut download = 0;
    for name in &names {
        let (package, source) = &offer.packages[name];
        println!("  {name} {}", package.version);
        download += source.size;
    }
    ask(&format!("Get {}?", size(download)), is_sure)?;
    for name in &names {
        let (package, source) = &offer.packages[name];
        let archive = server::fetch(package, source)?;
        change::install(system, package, &archive)?;
        println!("{name} {} is installed", package.version);
    }
    server::forget_downloads();
    Ok(())
}

fn remove(names: &[String]) -> Result<()> {
    let mut system = system()?;
    for name in names {
        let package = system.packages.get(name);
        let package = package.ok_or_else(|| format!("{name} is not installed"))?;
        if !package.is_extra {
            return Err(format!(
                "{name} belongs to the system and cannot be removed"
            ));
        }
        let mut others = system
            .packages
            .values()
            .filter(|other| !names.contains(&other.name));
        if let Some(other) = others.find(|other| other.needs.contains(name)) {
            return Err(format!("{} needs {name}", other.name));
        }
    }
    for name in names {
        change::remove(&mut system, name)?;
        println!("{name} is removed");
    }
    Ok(())
}

fn rollback(is_sure: bool) -> Result<()> {
    let current = System::current()?;
    if change::forget_trial(&current)? {
        return Ok(());
    }
    let older = System::all().into_iter().rev();
    let mut older = older.filter(|version| order(version) < order(&current));
    let version = older.next().ok_or("there is no older version here")?;
    ask(
        &format!("Go back from Ristux {current} to {version}?"),
        is_sure,
    )?;
    change::choose(&version)
}

fn release(wanted: &Wanted) -> Result<()> {
    let need = |value: &Option<PathBuf>, name: &str| {
        value
            .clone()
            .ok_or_else(|| format!("'release' needs --{name}"))
    };
    if wanted.keys.is_empty() {
        return Err("'release' needs --key".into());
    }
    let extras: Vec<_> = wanted.words.iter().map(PathBuf::from).collect();
    server::release(
        &wanted.keys,
        &need(&wanted.from, "from")?,
        &extras,
        &wanted.date,
        &need(&wanted.output, "output")?,
    )
}
