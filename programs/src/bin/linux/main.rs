//! Gets systems that were made for Linux, and runs their programs in a sandbox.
//! `docs/linux.md` has the design.

mod packages;
mod source;
mod windows;

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead, IsTerminal, Write},
    os::unix::{
        fs::{DirBuilderExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

use ristux_programs::{
    args::{self, Known},
    describe, path, people,
};

const KNOWN: Known = Known {
    short: "s:r:w:n:f:yh",
    long: &[
        ("system=", 's'),
        ("read=", 'r'),
        ("write=", 'w'),
        ("net=", 'n'),
        ("from=", 'f'),
        ("yes", 'y'),
        ("help", 'h'),
    ],
    stops_early: true,
};

const HELP: &str = "\
Usage: linux add [--from=ARCHIVE] NAME
       linux search [-s NAME] WORD...
       linux install [-s NAME] PACKAGE...
       linux uninstall [-s NAME] PACKAGE...
       linux packages [-s NAME]
       linux upgrade [-s NAME]
       linux outdated [-s NAME]
       linux run [OPTION]... COMMAND [ARGUMENT]...
       linux shell [OPTION]...
       linux list
       linux use NAME
       linux remove [-y] NAME
Run programs that were made for Linux. They come with a system of their own, which is in
a directory and changes nothing outside.

  add        get a system: 'alpine', which is small, or 'debian', for which there is more
  search     find packages by their name and description. '*' marks those that are there
  install    add packages to it, such as python3 or nodejs
  uninstall  remove packages, and what only they needed
  packages   show the packages that somebody has asked for
  upgrade    get the newest version of its packages
  outdated   show the packages for which there is a newer version, in all systems
  run        run one of its programs
  shell      the same with its shell
  list       show the systems that are here
  use        say which one is meant without -s
  remove     delete one, with everything that was installed in it

  -s, --system=NAME    not the usual system, but this one
  -r, --read=PATH      a file or directory that the program can also read
  -w, --write=PATH     one that it can also change
  -n, --net=none|all   without a network. The usual setting is with one.
  -f, --from=ARCHIVE   make a system of an archive (tar) that has all its files
  -y, --yes            do not ask

A program can use the working directory, unless that is the home directory itself or
belongs to the system. It has another home directory, which stays, and nothing else of
yours. 'sandbox run --root=/var/lib/linux/NAME' has more options.

Only root can use add, install, uninstall, upgrade, outdated, use, and remove.
";

const PLACE: &str = "/var/lib/linux";
/// A link to the system that is meant if nobody says which one.
const USUAL: &str = "default";
/// Where the working directory of a user can be.
const PLACES: [&str; 6] = ["/home", "/root", "/srv", "/mnt", "/media", "/tmp"];

type Result<T> = std::result::Result<T, String>;

#[derive(Default)]
struct Wanted {
    system: Option<String>,
    /// Options for `sandbox`.
    rights: Vec<OsString>,
    has_network: Option<bool>,
    archive: Option<PathBuf>,
    is_sure: bool,
    words: Vec<OsString>,
}

fn main() -> ExitCode {
    let mut args = args::all().into_iter();
    let word = args.next().unwrap_or_default();
    if word == windows::KEEP_BUS {
        let root = args.next().unwrap_or_default();
        return match windows::keep_bus(&path(&root)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    let result = parse(args).and_then(|wanted| match (&*word, wanted) {
        (b"-h" | b"--help" | b"help", _) | (_, None) => {
            print!("{HELP}");
            Ok(())
        }
        (b"add", Some(wanted)) => add(&wanted),
        (b"search", Some(wanted)) => packages::search(&wanted),
        (b"install", Some(wanted)) => install(&wanted),
        (b"uninstall", Some(wanted)) => uninstall(&wanted),
        (b"packages", Some(wanted)) => packages::list(&wanted),
        (b"upgrade", Some(wanted)) => upgrade(&wanted),
        (b"outdated", Some(wanted)) => outdated(&wanted),
        (b"run", Some(wanted)) => run(&wanted),
        (b"shell", Some(wanted)) => shell(wanted),
        (b"list", Some(_)) => list(),
        (b"use", Some(wanted)) => choose(&wanted),
        (b"remove", Some(wanted)) => remove(&wanted),
        _ => Err(
            "this needs add, search, install, uninstall, packages, upgrade, outdated, run, \
             shell, list, use, or remove. Try 'linux --help'"
                .into(),
        ),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("linux: {err}");
            // As `sandbox` does, so that it is not taken for the status of the program.
            ExitCode::from(if &*word == b"run" { 125 } else { 1 })
        }
    }
}

/// Nothing if only the help is wanted.
fn parse(args: impl IntoIterator<Item = Vec<u8>>) -> Result<Option<Wanted>> {
    let found = KNOWN.parse(args)?;
    let mut wanted = Wanted::default();
    for (letter, value) in found.options {
        let value = value.unwrap_or_default();
        let text = String::from_utf8_lossy(&value);
        let mut right = |option: &str| {
            let mut right = OsString::from(option);
            right.push(path(&value));
            wanted.rights.push(right);
        };
        match letter {
            's' => wanted.system = Some(checked(&text)?),
            'r' => right("--read="),
            'w' => right("--write="),
            'n' => {
                wanted.has_network = Some(match &*text {
                    "none" => false,
                    "all" => true,
                    _ => return Err("the network can be none or all".into()),
                });
            }
            'f' => wanted.archive = Some(path(&value)),
            'y' => wanted.is_sure = true,
            _ => return Ok(None),
        }
    }
    let words = found.rest.iter();
    wanted.words = words.map(|word| path(word).into_os_string()).collect();
    Ok(Some(wanted))
}

/// A name that can be that of a directory in `PLACE`.
fn checked(name: &str) -> Result<String> {
    let is_usual = |char: char| char.is_ascii_alphanumeric() || "-_.".contains(char);
    match !name.is_empty() && !name.starts_with('.') && name.chars().all(is_usual) {
        true => Ok(name.into()),
        false => Err(format!("a system cannot have the name '{name}'")),
    }
}

fn failed(place: &Path) -> impl Fn(io::Error) -> String + use<> {
    let place = place.display().to_string();
    move |err| format!("{place}: {}", describe(&err))
}

fn check_root(what: &str) -> Result<()> {
    // SAFETY: this has no arguments and cannot fail.
    match unsafe { libc::geteuid() } {
        0 => Ok(()),
        _ => Err(format!("only root can do this. Try 'sudo linux {what}'")),
    }
}

/// The only word, which has to be the name of a system.
fn only_name(wanted: &Wanted) -> Result<String> {
    match &wanted.words[..] {
        [name] => checked(&name.to_string_lossy()),
        _ => Err("this needs the name of one system, such as 'alpine' or 'debian'".into()),
    }
}

/// The directory of the system that is meant.
fn system(wanted: &Wanted) -> Result<PathBuf> {
    let name = wanted.system.as_deref();
    let place = Path::new(PLACE).join(name.unwrap_or(USUAL));
    fs::canonicalize(&place).map_err(|err| match (err.kind(), name) {
        (io::ErrorKind::NotFound, None) => {
            "there is no system yet. Get one with 'sudo linux add alpine' or \
             'sudo linux add debian'"
                .into()
        }
        (io::ErrorKind::NotFound, Some(name)) => {
            format!("there is no system '{name}'. 'linux list' shows those that are here")
        }
        _ => format!("{}: {}", place.display(), describe(&err)),
    })
}

fn set_usual(name: &str) -> Result<()> {
    let link = Path::new(PLACE).join(USUAL);
    match fs::remove_file(&link) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(failed(&link)(err)),
        _ => {}
    }
    symlink(name, &link).map_err(failed(&link))
}

fn add(wanted: &Wanted) -> Result<()> {
    let name = only_name(wanted)?;
    check_root(&format!("add {name}"))?;
    let all = Path::new(PLACE);
    let place = all.join(&name);
    if name == USUAL || place.exists() {
        return Err(format!("there is a system '{name}' already"));
    }
    fs::create_dir_all(all).map_err(failed(all))?;
    // Under another name until it is complete. An old one is from a try that was interrupted.
    let new = all.join(format!(".new-{name}"));
    if new.exists() {
        fs::remove_dir_all(&new).map_err(failed(&new))?;
    }
    fs::create_dir(&new).map_err(failed(&new))?;
    let result = fill(&new, &name, wanted.archive.as_deref())
        .and_then(|()| fs::rename(&new, &place).map_err(failed(&place)));
    if let Err(err) = result {
        let _ = fs::remove_dir_all(&new);
        return Err(err);
    }
    if !all.join(USUAL).exists() {
        set_usual(&name)?;
    }
    println!("{} is ready.", title(&place));
    println!("  sudo linux install -s {name} PACKAGE...   adds programs");
    println!("  linux run -s {name} COMMAND...            runs one");
    Ok(())
}

fn fill(new: &Path, name: &str, archive: Option<&Path>) -> Result<()> {
    let system = new.join("system");
    fs::create_dir(&system).map_err(failed(&system))?;
    let archive = match archive {
        Some(archive) => archive.to_owned(),
        None => source::get(name, new)?,
    };
    let status = Command::new("/bin/tar")
        .args(["-xpf".as_ref(), archive.as_os_str()])
        .args(["-C".as_ref(), system.as_os_str()])
        .status()
        .map_err(|err| format!("tar: {}", describe(&err)))?;
    if !status.success() {
        return Err(format!("{}: cannot be unpacked", archive.display()));
    }
    if archive.starts_with(new) {
        fs::remove_file(&archive).map_err(failed(&archive))?;
    }
    // What does not depend on the archive, but on this computer.
    for dir in ["dev", "proc", "tmp", "run", "home", "root", "etc"] {
        let dir = system.join(dir);
        fs::create_dir_all(&dir).map_err(failed(&dir))?;
    }
    for file in [
        "etc/resolv.conf",
        "etc/hosts",
        "etc/hostname",
        "etc/machine-id",
    ] {
        // A link leads somewhere in the other system, where the sandbox can cover nothing.
        if !people::is_inside(&system, file) || !system.join(file).exists() {
            put(&system, file, "")?;
        }
    }
    let (place, text) = windows::SOUND_SETTINGS;
    if fs::symlink_metadata(system.join(place)).is_err() {
        put(&system, place, text)?;
    }
    add_people(&system)?;
    // Nothing in an archive can have replaced this directory itself.
    for entry in fs::read_dir(&system).map_err(failed(&system))? {
        let entry = entry.map_err(failed(&system))?;
        let place = new.join(entry.file_name());
        fs::rename(entry.path(), &place).map_err(failed(&place))?;
    }
    fs::remove_dir(&system).map_err(failed(&system))
}

/// How a system calls itself.
fn title(place: &Path) -> String {
    let text = fs::read_to_string(place.join("etc/os-release")).unwrap_or_default();
    let mut lines = text.lines();
    let name = lines.find_map(|line| line.strip_prefix("PRETTY_NAME="));
    name.map_or_else(
        || "The system".into(),
        |name| name.trim_matches('"').to_owned(),
    )
}

/// `sandbox` with the options that are always the same.
fn sandbox(root: &Path, has_network: bool) -> Command {
    let mut command = Command::new("/bin/sandbox");
    let mut option = OsString::from("--root=");
    option.push(root);
    let net = if has_network {
        "--net=all"
    } else {
        "--net=none"
    };
    command.arg("run").arg(option).arg(net);
    command
}

/// Writes a file of a system, for good. A link there is replaced and not followed, because it
/// could lead to a file of Ristux.
fn put(root: &Path, file: &str, text: &str) -> Result<()> {
    let place = root.join(file.trim_start_matches('/'));
    let dir = place.parent().unwrap_or(root);
    let inside = dir.strip_prefix(root).unwrap_or(dir).to_string_lossy();
    if !people::is_inside(root, &inside) {
        return Err(format!(
            "{} is a link, but has to be a directory",
            dir.display()
        ));
    }
    let new = dir.join(".new-by-ristux");
    match fs::remove_file(&new) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(failed(&new)(err)),
        _ => {}
    }
    fs::File::create_new(&new)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&new, &place))
        .map_err(failed(&place))
}

/// Writes the names of people into the system, where scripts of packages may add others.
fn add_people(root: &Path) -> Result<()> {
    for (file, text) in people::missing(root).map_err(failed(root))? {
        put(root, file, &text)?;
    }
    Ok(())
}

/// What fits to the manager of packages of a system.
fn fitting<'a>(root: &Path, alpine: &'a str, debian: &'a str) -> Result<&'a str> {
    if root.join("sbin/apk").exists() {
        Ok(alpine)
    } else if root.join("usr/bin/apt-get").exists() {
        Ok(debian)
    } else {
        Err(format!(
            "{} has neither apk nor apt. Use its own program in 'linux shell -w {}'",
            title(root),
            root.display()
        ))
    }
}

/// A command that runs one of the managers of packages, which may change the system.
fn manager(root: &Path, words: &[OsString], alpine: &str, debian: &str) -> Result<Command> {
    add_people(root)?;
    let script = fitting(root, alpine, debian)?;
    let mut right = OsString::from("--write=");
    right.push(root);
    let mut command = sandbox(root, true);
    command
        .arg(right)
        .args(["--", "/bin/sh", "-c", script, "sh"]);
    command.args(words).current_dir("/");
    Ok(command)
}

fn manage(wanted: &Wanted, words: &[OsString], alpine: &str, debian: &str) -> Result<()> {
    let status = manager(&system(wanted)?, words, alpine, debian)?.status();
    let status = status.map_err(|err| format!("sandbox: {}", describe(&err)))?;
    match status.success() {
        true => Ok(()),
        false => Err("the packages could not be changed".into()),
    }
}

fn install(wanted: &Wanted) -> Result<()> {
    let words = packages::names(wanted)?;
    check_root(&format!("install {}", words.join(" ")))?;
    add_packages(wanted, &wanted.words)?;
    let missing = windows::missing(&system(wanted)?);
    if missing.is_empty() {
        return Ok(());
    }
    println!("Programs with windows also need {}:", missing.join(", "));
    let missing: Vec<_> = missing.into_iter().map(OsString::from).collect();
    add_packages(wanted, &missing)
}

fn add_packages(wanted: &Wanted, names: &[OsString]) -> Result<()> {
    manage(
        wanted,
        names,
        "exec apk add --update-cache \"$@\"",
        "export DEBIAN_FRONTEND=noninteractive; apt-get -q update &&
         exec apt-get -q -y --no-install-recommends install \"$@\"",
    )
}

fn uninstall(wanted: &Wanted) -> Result<()> {
    let words = packages::names(wanted)?;
    check_root(&format!("uninstall {}", words.join(" ")))?;
    let root = system(wanted)?;
    // `apk` says nothing about names that it does not know.
    let there = packages::installed(&root);
    if let Some(name) = words.iter().find(|name| there.iter().all(|it| it.name != **name)) {
        return Err(format!("{name} is not installed"));
    }
    manage(
        wanted,
        &wanted.words,
        "exec apk del \"$@\"",
        "export DEBIAN_FRONTEND=noninteractive; exec apt-get -q -y --autoremove remove \"$@\"",
    )
}

fn upgrade(wanted: &Wanted) -> Result<()> {
    if !wanted.words.is_empty() {
        return Err("'upgrade' gets everything, and needs no names".into());
    }
    check_root("upgrade")?;
    manage(
        wanted,
        &[],
        "exec apk upgrade --update-cache",
        "export DEBIAN_FRONTEND=noninteractive; apt-get -q update &&
         exec apt-get -q -y upgrade",
    )
}

/// The working directory, if a program may use it.
fn project() -> Option<PathBuf> {
    let here = env::current_dir().and_then(fs::canonicalize).ok()?;
    let home = env::var_os("HOME").and_then(|home| fs::canonicalize(home).ok());
    let is_place = PLACES.iter().any(|place| here == Path::new(place));
    let is_in_place = PLACES.iter().any(|place| here.starts_with(place));
    (is_in_place && !is_place && home.as_ref() != Some(&here)).then_some(here)
}

/// The home directory that programs of a system have.
fn own_home(root: &Path) -> Result<PathBuf> {
    let home = env::var_os("HOME").ok_or("there is no home directory")?;
    let name = root.file_name().unwrap_or(OsStr::new(USUAL));
    let place = Path::new(&home).join(".local/share/linux").join(name);
    let mut builder = fs::DirBuilder::new();
    let made = builder.recursive(true).mode(0o700).create(&place);
    made.map_err(failed(&place))?;
    Ok(place)
}

fn run(wanted: &Wanted) -> Result<()> {
    if wanted.words.is_empty() {
        return Err("there is no command to run".into());
    }
    let root = system(wanted)?;
    let mut command = sandbox(&root, wanted.has_network.unwrap_or(true));
    let mut home = OsString::from("--home=");
    home.push(own_home(&root)?);
    command.arg(home).arg("--gpu");
    if windows::desktop().is_some() {
        command.arg("--windows");
        if let Err(err) = windows::add_bus(&root, &mut command) {
            // Nearly all programs do without it.
            eprintln!("linux: {err}");
        }
    }
    let project = project();
    // What a browser loads should be where people look for it.
    let shared = windows::desktop().and_then(|_| windows::downloads());
    if let Some(place) = shared.filter(|place| project.as_ref() != Some(place)) {
        let mut right = OsString::from("--write=");
        right.push(place);
        command.arg(right);
    }
    match project {
        Some(place) => {
            let mut right = OsString::from("--write=");
            right.push(place);
            command.arg(right);
        }
        None if wanted.rights.is_empty() && io::stderr().is_terminal() => {
            eprintln!("linux: the program cannot see this directory. Go to one below, or use -w");
        }
        None => {}
    }
    command.args(&wanted.rights).arg("--").args(&wanted.words);
    Err(format!("sandbox: {}", describe(&command.exec())))
}

fn shell(mut wanted: Wanted) -> Result<()> {
    if !wanted.words.is_empty() {
        return Err("'shell' needs no command. 'linux run' has one".into());
    }
    let has_bash = system(&wanted)?.join("bin/bash").exists();
    let shell = if has_bash { "/bin/bash" } else { "/bin/sh" };
    wanted.words = [shell, "-l"].map(OsString::from).into();
    run(&wanted)
}

/// Shows which packages are not the newest, for `pkg`, which reminds people.
fn outdated(wanted: &Wanted) -> Result<()> {
    check_root("outdated")?;
    let roots = match wanted.system {
        Some(_) => vec![system(wanted)?],
        None => names()
            .iter()
            .map(|name| Path::new(PLACE).join(name))
            .collect(),
    };
    for root in roots {
        let command = manager(
            &root,
            &[],
            "apk update -q && exec apk version -l '<'",
            "apt-get -q -q update && exec apt-get -q -q -s upgrade",
        );
        // One without packages is up to its owner.
        let Ok(mut command) = command else { continue };
        let output = command.stderr(Stdio::inherit()).output();
        let output = output.map_err(|err| format!("sandbox: {}", describe(&err)))?;
        if !output.status.success() {
            return Err(format!("{} did not say what is new", title(&root)));
        }
        for name in old_packages(&String::from_utf8_lossy(&output.stdout)) {
            println!("{name}");
        }
    }
    Ok(())
}

/// Finds the names in what `apk version` prints, such as `musl-1.2.5-r9  < 1.2.5-r10`, and in what
/// `apt-get -s upgrade` prints, such as `Inst libc6 [2.41-1] (2.41-2 Debian:13)`.
fn old_packages(text: &str) -> Vec<&str> {
    let name = |line| {
        let mut words = str::split_whitespace(line);
        let first = words.next()?;
        let second = words.next()?;
        match (first, second) {
            ("Inst", name) => Some(name),
            // The version and the number of the package follow the name.
            (package, "<") => Some(packages::split(package).0),
            _ => None,
        }
    };
    text.lines().filter_map(name).collect()
}

/// All systems that are here.
fn names() -> Vec<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(PLACE).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != USUAL && !name.starts_with('.') {
            names.push(name);
        }
    }
    names.sort();
    names
}

fn list() -> Result<()> {
    let all = Path::new(PLACE);
    let usual = fs::read_link(all.join(USUAL)).unwrap_or_default();
    let names = names();
    for name in &names {
        let mark = if Path::new(name) == usual { "*" } else { " " };
        println!("{mark} {name:<12} {}", title(&all.join(name)));
    }
    if names.is_empty() {
        eprintln!("There is no system yet. Get one with 'sudo linux add alpine'.");
    }
    Ok(())
}

fn choose(wanted: &Wanted) -> Result<()> {
    let name = only_name(wanted)?;
    check_root(&format!("use {name}"))?;
    system(&Wanted {
        system: Some(name.clone()),
        ..Wanted::default()
    })?;
    if name == USUAL {
        return Err(format!("a system cannot have the name '{name}'"));
    }
    set_usual(&name)
}

fn remove(wanted: &Wanted) -> Result<()> {
    let name = only_name(wanted)?;
    check_root(&format!("remove {name}"))?;
    if name == USUAL {
        return Err("this needs the real name of a system".into());
    }
    let place = system(&Wanted {
        system: Some(name.clone()),
        ..Wanted::default()
    })?;
    if !wanted.is_sure {
        print!("Delete {} with everything in it? [y/N] ", place.display());
        let _ = io::stdout().flush();
        let mut answer = String::new();
        let _ = io::stdin().lock().read_line(&mut answer);
        if !["y", "yes"].contains(&answer.trim().to_lowercase().as_str()) {
            return Err("nothing was deleted".into());
        }
    }
    // From here on, nobody can start something in it.
    let old = Path::new(PLACE).join(format!(".old-{name}"));
    fs::rename(&place, &old).map_err(failed(&place))?;
    fs::remove_dir_all(&old).map_err(failed(&old))?;
    let link = Path::new(PLACE).join(USUAL);
    if fs::read_link(&link).is_ok_and(|usual| usual == Path::new(&name)) {
        fs::remove_file(&link).map_err(failed(&link))?;
        // The one that is left is meant from now on.
        let mut others = fs::read_dir(PLACE).into_iter().flatten().flatten();
        let other = others.find(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."));
        if let Some(other) = other {
            set_usual(&other.file_name().to_string_lossy())?;
        }
    }
    Ok(())
}

/// Runs a program of this system, and gives what it prints.
fn output(program: &str, args: &[&OsStr]) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    let output = command
        .output()
        .map_err(|err| format!("{program}: {}", describe(&err)))?;
    match output.status.success() {
        true => Ok(String::from_utf8_lossy(&output.stdout).into_owned()),
        false => Err(format!("{program} did not work")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_old() {
        let apk = "Installed:      Available:\nmusl-1.2.5-r9    < 1.2.5-r10\nfirefox-esr-140.1.0-r0 < 140.2.0-r0\n";
        assert_eq!(old_packages(apk), ["musl", "firefox-esr"]);
        let apt = "NOTE: This is only a simulation!\nInst libc6 [2.41-1] (2.41-2 Debian:13 [amd64])\nConf libc6 (2.41-2)\n";
        assert_eq!(old_packages(apt), ["libc6"]);
    }
}
