//! Makes new versions of the system, and goes from one to another.
//!
//! A new version is complete before anything leads to it. `docs/updates.md` has the steps.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt, chown, symlink},
    path::{Path, PathBuf},
};

use ristux_programs::describe;

use super::{
    Result, archive,
    server::{self, Offer, STATE},
    store::{self, Kind, Package, SYSTEM, System, line_of, write_whole},
};

/// What GRUB and this program tell each other. GRUB can only write to it in place.
const MENU: &str = "/boot/grub/grubenv";
const MENU_SIZE: usize = 1024;
const MENU_HEAD: &str = "# GRUB Environment Block\n";
/// The version that is tried, until it has shown that it works.
const TRIAL: &str = "/var/lib/pkg/trial";
/// Where GRUB finds the kernels if the system is on an encrypted partition, which it cannot read.
const LOADABLE: &str = "/boot/system";
const KEYBOARD: &str = "/etc/vconsole.conf";
const LOG: &str = "/var/log/pkg.log";

fn failed(place: &Path) -> impl Fn(io::Error) -> String + use<> {
    let place = place.display().to_string();
    move |err| format!("{place}: {}", describe(&err))
}

/// Says something, and keeps it for later.
fn note(text: &str) {
    println!("{text}");
    let file = OpenOptions::new().create(true).append(true).open(LOG);
    if let Ok(mut file) = file {
        let _ = writeln!(file, "{text}");
    }
}

/// The version that the boot loader has chosen, if it knows versions.
fn started() -> Option<String> {
    let line = fs::read_to_string("/proc/cmdline").ok()?;
    let init = line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("init=/system/"))?;
    Some(init.split('/').next()?.to_owned())
}

struct Menu(BTreeMap<String, String>);

impl Menu {
    fn read() -> Option<Self> {
        let text = fs::read(MENU).ok()?;
        let text = String::from_utf8_lossy(&text).into_owned();
        let lines = text.lines().filter(|line| !line.starts_with('#'));
        let pairs = lines.filter_map(|line| line.split_once('='));
        Some(Self(
            pairs
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        ))
    }

    fn set(&mut self, name: &str, value: &str) {
        self.0.insert(name.into(), value.into());
    }

    fn block(&self) -> Option<Vec<u8>> {
        let mut text = MENU_HEAD.to_owned();
        for (name, value) in self.0.iter().filter(|(_, value)| !value.is_empty()) {
            text += &format!("{name}={value}\n");
        }
        let mut block = text.into_bytes();
        (block.len() <= MENU_SIZE).then(|| block.resize(MENU_SIZE, b'#'))?;
        Some(block)
    }

    fn save(&self) -> Result<()> {
        let place = Path::new(MENU);
        let block = self
            .block()
            .ok_or("the settings of the boot menu are too long")?;
        let file = OpenOptions::new()
            .write(true)
            .open(place)
            .map_err(failed(place))?;
        file.write_all_at(&block, 0).map_err(failed(place))?;
        file.sync_all().map_err(failed(place))
    }
}

/// What would change with an offer.
pub struct Plan {
    pub new: System,
    /// Packages that have to be fetched, and how large they are there.
    pub fetched: Vec<String>,
    pub download: u64,
    pub removed: Vec<String>,
}

pub fn plan(current: &System, offer: &Offer) -> Plan {
    let mut plan = Plan {
        new: System {
            version: offer.version.clone(),
            packages: BTreeMap::new(),
        },
        fetched: Vec::new(),
        download: 0,
        removed: Vec::new(),
    };
    let own = |name: &str| current.packages.get(name);
    for (name, (package, source)) in &offer.packages {
        // Extras only come if somebody has asked for them here.
        if package.is_extra && own(name).is_none() {
            continue;
        }
        match own(name).filter(|old| old.content == package.content) {
            Some(old) => {
                let files = old.files.clone();
                let package = Package {
                    files,
                    ..package.clone()
                };
                plan.new.packages.insert(name.clone(), package);
            }
            None => {
                plan.fetched.push(name.clone());
                plan.download += source.size;
                plan.new.packages.insert(name.clone(), package.clone());
            }
        }
    }
    for (name, package) in &current.packages {
        if offer.packages.contains_key(name) {
            continue;
        }
        // What somebody has added from elsewhere stays.
        match package.is_extra {
            true => drop(plan.new.packages.insert(name.clone(), package.clone())),
            false => plan.removed.push(name.clone()),
        }
    }
    plan
}

/// Room on the disk with the system, in bytes.
fn free_room() -> u64 {
    // SAFETY: the structure is plain data, and the path ends with a zero.
    unsafe {
        let mut data: libc::statvfs = std::mem::zeroed();
        match libc::statvfs(c"/system".as_ptr(), &raw mut data) {
            0 => data.f_bavail as u64 * data.f_frsize as u64,
            _ => u64::MAX,
        }
    }
}

/// Makes the directory of a new version.
pub fn build(current: &System, plan: Plan, offer: &Offer) -> Result<()> {
    let Plan {
        mut new,
        fetched,
        download,
        ..
    } = plan;
    let unpacked: u64 = fetched.iter().map(|name| new.packages[name].size).sum();
    // Names, directories, and what others write meanwhile.
    let needed = unpacked + download + (64 << 20);
    if free_room() < needed {
        return Err(format!(
            "there is not enough room; this needs {} MB",
            needed >> 20
        ));
    }
    let archives: Vec<_> = fetched
        .iter()
        .map(|name| {
            let (package, source) = &offer.packages[name];
            Ok((name, server::fetch(package, source)?))
        })
        .collect::<Result<_>>()?;
    let from = System::dir(&current.version);
    let dir = Path::new(SYSTEM).join(format!(".new-{}", new.version));
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(failed(&dir))?;
    }
    for name in ["bin", "etc", "lib", "usr", "boot"] {
        let place = dir.join(name);
        fs::create_dir_all(&place).map_err(failed(&place))?;
    }
    for (name, package) in &new.packages {
        if fetched.contains(name) {
            continue;
        }
        for line in &package.files {
            let shared = store::share(&from, &dir, line);
            shared.map_err(|err| format!("{name}: {line}: {}", describe(&err)))?;
        }
    }
    for (name, archive) in archives {
        let files =
            archive::unpack(&archive, &dir).map_err(|err| format!("{name}: {}", describe(&err)))?;
        let package = new.packages.get_mut(name).ok_or("a package has vanished")?;
        if store::content(&files) != package.content {
            return Err(format!(
                "{name} does not have the contents that the list says"
            ));
        }
        package.files = files;
    }
    new.save(&dir)?;
    let place = System::dir(&new.version);
    if place.exists() {
        fs::remove_dir_all(&place).map_err(failed(&place))?;
    }
    // Nothing leads to it before all of it is on the disk.
    // SAFETY: this has no arguments.
    unsafe { libc::sync() };
    fs::rename(&dir, &place).map_err(failed(&place))?;
    // SAFETY: as above.
    unsafe { libc::sync() };
    server::forget_downloads();
    Ok(())
}

/// Lets the next start try a version, or goes to it now if the boot loader knows no versions.
pub fn choose(version: &str) -> Result<()> {
    if started().is_none() {
        let previous = System::current()?;
        settle(version)?;
        clean(Some(&previous));
        note(&format!(
            "This is Ristux {version} now, apart from the kernel, which came from elsewhere."
        ));
        return Ok(());
    }
    let mut menu = Menu::read().ok_or_else(|| format!("{MENU} cannot be read"))?;
    make_loadable(version)?;
    menu.set("next", version);
    server::make_dir(STATE)?;
    write_whole(Path::new(TRIAL), format!("{version}\n").as_bytes(), 0o644)?;
    menu.save()?;
    println!(
        "Ristux {version} is ready. Restart the computer to use it. If it does not start, \
              restart again: then it is Ristux {} as before.",
        System::current()?
    );
    Ok(())
}

/// Copies what GRUB loads to its own partition, if there is one.
fn make_loadable(version: &str) -> Result<()> {
    if !Path::new(LOADABLE).is_dir() {
        return Ok(());
    }
    let from = System::dir(version).join("boot");
    let place = Path::new(LOADABLE).join(version).join("boot");
    fs::create_dir_all(&place).map_err(failed(&place))?;
    for entry in fs::read_dir(&from).map_err(failed(&from))? {
        let entry = entry.map_err(failed(&from))?;
        let to = place.join(entry.file_name());
        fs::copy(entry.path(), &to).map_err(failed(&to))?;
    }
    // SAFETY: this has no arguments.
    unsafe { libc::sync() };
    Ok(())
}

/// The passphrase of an encrypted disk is asked for with the keyboard of the last start.
fn keep_keyboard() -> Option<()> {
    let mut menu = Menu::read().filter(|menu| menu.0.contains_key("locked"))?;
    let text = fs::read_to_string(KEYBOARD).ok()?;
    let layout = text.lines().find_map(|line| line.strip_prefix("KEYMAP="))?;
    let layout = layout.trim().trim_matches('"');
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    let is_new = menu.0.get("keyboard").is_none_or(|old| old != layout);
    if is_new && !layout.is_empty() && layout.bytes().all(is_plain) {
        menu.set("keyboard", layout);
        menu.save().ok()?;
    }
    Some(())
}

/// The version that starts next, or that has started but not shown yet that it works.
pub fn tried() -> Option<String> {
    trial().filter(|version| System::current().is_ok_and(|current| current != *version))
}

/// Keeps the current version instead of one that waits for a restart. Returns whether one did.
pub fn forget_trial(current: &str) -> Result<bool> {
    let Some(version) = tried() else {
        return Ok(false);
    };
    let mut menu = Menu::read().ok_or_else(|| format!("{MENU} cannot be read"))?;
    menu.set("next", "");
    menu.save()?;
    fs::remove_file(TRIAL).map_err(failed(Path::new(TRIAL)))?;
    println!("Ristux {version} does not start next. This stays Ristux {current}.");
    Ok(true)
}

fn trial() -> Option<String> {
    Some(fs::read_to_string(TRIAL).ok()?.trim().to_owned())
}

/// The first program calls this at each start, before anything else.
pub fn start(version: &str) -> Result<()> {
    keep_keyboard();
    if let Some(tried) = trial()
        && tried != version
    {
        note(&format!(
            "Ristux {tried} did not run for long enough to show that it works, so this is Ristux {version} again."
        ));
        let _ = fs::remove_file(TRIAL);
    }
    if System::current().is_ok_and(|current| current == version) {
        return Ok(());
    }
    settle(version)
}

/// The new version has started, and people can log in.
pub fn confirm() -> Result<()> {
    let (Some(version), Some(started)) = (trial(), started()) else {
        return Ok(());
    };
    if version != started {
        return Ok(());
    }
    let mut menu = Menu::read().ok_or_else(|| format!("{MENU} cannot be read"))?;
    let previous = menu.0.get("saved").cloned();
    menu.set("saved", &version);
    menu.save()?;
    fs::remove_file(TRIAL).map_err(failed(Path::new(TRIAL)))?;
    note(&format!("Ristux {version} works, and starts from now on."));
    clean(previous.as_deref());
    Ok(())
}

/// Removes all versions but this one and the one before.
pub fn clean(previous: Option<&str>) {
    let Ok(current) = System::current() else {
        return;
    };
    let menu = Menu::read().map(|menu| menu.0).unwrap_or_default();
    let mut kept: BTreeSet<String> = [Some(current.clone()), previous.map(str::to_owned), trial()]
        .into_iter()
        .flatten()
        .chain(menu.into_values())
        .collect();
    if previous.is_none() {
        let older = System::all().into_iter().rev();
        kept.extend(
            older
                .filter(|version| store::order(version) < store::order(&current))
                .take(1),
        );
    }
    let entries = fs::read_dir(SYSTEM).into_iter().flatten().flatten();
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_unfinished = name.starts_with(".new-");
        if is_unfinished || store::is_version(&name) && !kept.contains(&name) {
            if !is_unfinished {
                println!("Removing Ristux {name}");
            }
            let _ = fs::remove_dir_all(entry.path());
            let _ = fs::remove_dir_all(Path::new(LOADABLE).join(&name));
        }
    }
}

/// Makes a version the one that is used: its settings, its accounts, and then the link that all
/// programs go through. It can be repeated when it was interrupted.
fn settle(version: &str) -> Result<()> {
    let old = System::current().ok();
    let new_dir = System::dir(version);
    if !new_dir.is_dir() {
        return Err(format!("there is no Ristux {version} here"));
    }
    let old_dir = old.as_deref().map(System::dir);
    merge_settings(old_dir.as_deref(), &new_dir, Path::new("/etc"))?;
    add_accounts(&new_dir, Path::new("/etc"))?;
    let (link, next) = (
        Path::new(SYSTEM).join("current"),
        Path::new(SYSTEM).join(".current"),
    );
    let _ = fs::remove_file(&next);
    symlink(version, &next).map_err(failed(&next))?;
    fs::rename(&next, &link).map_err(failed(&link))
}

/// All files and links below a directory, with their paths there.
fn names_below(dir: &Path) -> BTreeSet<String> {
    fn look(dir: &Path, above: &str, found: &mut BTreeSet<String>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = format!("{above}{name}");
            match entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                true => look(&entry.path(), &format!("{path}/"), found),
                false => drop(found.insert(path)),
            }
        }
    }
    let mut found = BTreeSet::new();
    look(dir, "", &mut found);
    found
}

/// Settings that nobody has changed become those of the new version. All others stay.
fn merge_settings(old: Option<&Path>, new: &Path, etc: &Path) -> Result<()> {
    let old = old.map(|dir| dir.join("etc"));
    let new = new.join("etc");
    let before = old.as_deref().map(names_below).unwrap_or_default();
    let after = names_below(&new);
    // The mode is left out, because somebody may only have closed a file to others.
    let contents = |dir: &Path, path: &str| {
        let line = line_of(dir, path).ok()?;
        Some(match store::parse(&line)?.0 {
            Kind::File { sum, .. } => sum.to_owned(),
            Kind::Link(target) => format!("-> {target}"),
        })
    };
    for path in before.union(&after) {
        let was = old.as_deref().and_then(|old| contents(old, path));
        let will = contents(&new, path);
        let is = contents(etc, path);
        if is == will || was == will {
            continue;
        }
        if is != was {
            if will.is_some() {
                note(&format!(
                    "/etc/{path} was changed here, so it stays. The new one is {}",
                    new.join(path).display()
                ));
            }
            continue;
        }
        let place = etc.join(path);
        if will.is_none() {
            fs::remove_file(&place).map_err(failed(&place))?;
            continue;
        }
        if let Some(above) = place.parent() {
            fs::create_dir_all(above).map_err(failed(above))?;
        }
        copy(&new.join(path), &place).map_err(failed(&place))?;
    }
    Ok(())
}

/// Puts a copy of a file or link in the place of another one, in one step.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut name = to.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    let _ = fs::remove_file(&new);
    match fs::read_link(from) {
        Ok(target) => symlink(target, &new)?,
        Err(_) => {
            fs::copy(from, &new)?;
            let mode = fs::symlink_metadata(to)
                .unwrap_or(fs::metadata(from)?)
                .permissions()
                .mode();
            fs::set_permissions(&new, fs::Permissions::from_mode(mode & 0o7777))?;
            File::open(&new)?.sync_all()?;
        }
    }
    fs::rename(new, to)
}

/// Adds the users and groups that a version needs and this computer does not have.
fn add_accounts(version: &Path, etc: &Path) -> Result<()> {
    let known = version.join("usr/share/ristux");
    for name in ["group", "passwd"] {
        let place = etc.join(name);
        let (Ok(wanted), Ok(mut text)) = (
            fs::read_to_string(known.join(name)),
            fs::read_to_string(&place),
        ) else {
            continue;
        };
        let field = |line: &str, index: usize| line.split(':').nth(index).unwrap_or("").to_owned();
        let mut added = Vec::new();
        for line in wanted.lines() {
            if text.lines().any(|own| field(own, 0) == field(line, 0)) {
                continue;
            }
            if text.lines().any(|own| field(own, 2) == field(line, 2)) {
                note(&format!(
                    "{}: cannot add {}, because the number {} is taken",
                    place.display(),
                    field(line, 0),
                    field(line, 2)
                ));
                continue;
            }
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text += line;
            text.push('\n');
            added.push(field(line, 0));
        }
        if added.is_empty() {
            continue;
        }
        if name == "passwd" {
            // Nobody can log in as one of these.
            let place = etc.join("shadow");
            let mut shadow = fs::read_to_string(&place).map_err(failed(&place))?;
            for name in &added {
                shadow += &format!("{name}:!::0:99999:7:::\n");
            }
            replace(&place, &shadow)?;
        }
        replace(&place, &text)?;
    }
    Ok(())
}

/// Replaces a file, and keeps its owner and mode.
fn replace(place: &Path, text: &str) -> Result<()> {
    let data = fs::metadata(place).map_err(failed(place))?;
    let mut name = place.as_os_str().to_owned();
    name.push(".tmp");
    let new = PathBuf::from(name);
    let write = || {
        let _ = fs::remove_file(&new);
        File::create_new(&new)?.set_permissions(fs::Permissions::from_mode(0o600))?;
        fs::write(&new, text)?;
        chown(&new, Some(data.uid()), Some(data.gid()))?;
        fs::set_permissions(&new, fs::Permissions::from_mode(data.mode() & 0o7777))?;
        File::open(&new)?.sync_all()?;
        fs::rename(&new, place)
    };
    write().map_err(failed(place))
}

/// Adds a package that is not part of the system to the version that runs.
pub fn install(system: &mut System, package: &Package, archive: &Path) -> Result<()> {
    let dir = System::dir(&system.version);
    let name = &package.name;
    let temporary = Path::new(SYSTEM).join(".new-package");
    let _ = fs::remove_dir_all(&temporary);
    fs::create_dir(&temporary).map_err(failed(&temporary))?;
    let result = (|| {
        let files = archive::unpack(archive, &temporary)
            .map_err(|err| format!("{name}: {}", describe(&err)))?;
        if store::content(&files) != package.content {
            return Err(format!(
                "{name} does not have the contents that the list says"
            ));
        }
        let old = system.packages.get(name);
        let own: BTreeSet<&str> = old.iter().flat_map(|package| package.paths()).collect();
        for line in &files {
            let path = store::parse(line).ok_or("a strange file")?.1;
            if !own.contains(path) && fs::symlink_metadata(dir.join(path)).is_ok() {
                return Err(format!(
                    "{name} has the file /{path}, which is already there"
                ));
            }
        }
        for line in &files {
            let path = store::parse(line).ok_or("a strange file")?.1;
            let place = dir.join(path);
            if let Some(above) = place.parent() {
                fs::create_dir_all(above).map_err(failed(above))?;
            }
            fs::rename(temporary.join(path), &place).map_err(failed(&place))?;
            let setting = Path::new("/").join(path);
            if path.starts_with("etc/") && fs::symlink_metadata(&setting).is_err() {
                if let Some(above) = setting.parent() {
                    fs::create_dir_all(above).map_err(failed(above))?;
                }
                copy(&place, &setting).map_err(failed(&setting))?;
            }
        }
        let new: BTreeSet<&str> = files
            .iter()
            .filter_map(|line| Some(store::parse(line)?.1))
            .collect();
        for path in own.difference(&new) {
            let _ = fs::remove_file(dir.join(path));
        }
        let package = Package {
            is_extra: true,
            files: files.clone(),
            ..package.clone()
        };
        system.packages.insert(name.clone(), package);
        system.save(&dir)
    })();
    let _ = fs::remove_dir_all(&temporary);
    result
}

pub fn remove(system: &mut System, name: &str) -> Result<()> {
    let dir = System::dir(&system.version);
    let package = system.packages.remove(name).ok_or("it is not installed")?;
    system.save(&dir)?;
    for path in package.paths() {
        let place = dir.join(path);
        let _ = fs::remove_file(&place);
        // Directories that are empty now belonged to it.
        let above = place.ancestors().skip(1).take_while(|above| *above != dir);
        for above in above.take_while(|above| above.parent() != Some(&dir)) {
            if fs::remove_dir(above).is_err() {
                break;
            }
        }
        if let Some(path) = path.strip_prefix("etc/") {
            let _ = fs::remove_file(Path::new("/etc").join(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pkg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(dir: &Path, path: &str, text: &str) {
        let place = dir.join(path);
        fs::create_dir_all(place.parent().unwrap()).unwrap();
        fs::write(place, text).unwrap();
    }

    #[test]
    fn settings() {
        let dir = directory("settings");
        let (old, new, etc) = (dir.join("old"), dir.join("new"), dir.join("etc"));
        for (path, was, is, will) in [
            ("same", "1", "1", "1"),
            ("newer", "1", "1", "2"),
            ("changed", "1", "own", "2"),
            ("changed-only", "1", "own", "1"),
            ("removed-here", "1", "", "2"),
            ("gone", "1", "1", ""),
            ("gone-changed", "1", "own", ""),
            ("a/b/added", "", "", "2"),
            ("added-before", "", "own", "2"),
        ] {
            for (place, text) in [
                (old.join("etc"), was),
                (etc.clone(), is),
                (new.join("etc"), will),
            ] {
                fs::create_dir_all(&place).unwrap();
                if !text.is_empty() {
                    put(&place, path, text);
                }
            }
        }
        symlink("a", old.join("etc/link")).unwrap();
        symlink("a", etc.join("link")).unwrap();
        symlink("b", new.join("etc/link")).unwrap();
        // Twice, as after an interruption.
        for _ in 0..2 {
            merge_settings(Some(&old), &new, &etc).unwrap();
        }
        let read = |path: &str| fs::read_to_string(etc.join(path)).unwrap_or_default();
        for (path, text) in [
            ("same", "1"),
            ("newer", "2"),
            ("changed", "own"),
            ("changed-only", "own"),
            ("removed-here", ""),
            ("gone", ""),
            ("gone-changed", "own"),
            ("a/b/added", "2"),
            ("added-before", "own"),
        ] {
            assert_eq!(read(path), text, "{path}");
        }
        assert_eq!(fs::read_link(etc.join("link")).unwrap(), Path::new("b"));
        // The way back is the same.
        merge_settings(Some(&new), &old, &etc).unwrap();
        assert_eq!((read("newer").as_str(), read("gone").as_str()), ("1", "1"));
        assert_eq!(read("changed"), "own");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accounts() {
        let dir = directory("accounts");
        put(
            &dir,
            "new/usr/share/ristux/passwd",
            "root:x:0:0::/:/a\nmodels:x:61:61::/:/b\nx:x:7:7::/:/b\n",
        );
        put(
            &dir,
            "new/usr/share/ristux/group",
            "root:x:0:\nmodels:x:61:\n",
        );
        put(
            &dir,
            "etc/passwd",
            "root:x:0:0:changed:/:/a\nbob:x:7:7::/:/a",
        );
        put(&dir, "etc/group", "root:x:0:\nmodels:x:99:bob\n");
        put(&dir, "etc/shadow", "root:!::::::\n");
        for _ in 0..2 {
            add_accounts(&dir.join("new"), &dir.join("etc")).unwrap();
        }
        let read = |path: &str| fs::read_to_string(dir.join("etc").join(path)).unwrap();
        assert_eq!(
            read("passwd"),
            "root:x:0:0:changed:/:/a\nbob:x:7:7::/:/a\nmodels:x:61:61::/:/b\n"
        );
        assert_eq!(read("group"), "root:x:0:\nmodels:x:99:bob\n");
        assert_eq!(read("shadow"), "root:!::::::\nmodels:!::0:99999:7:::\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn menu() {
        let mut menu = Menu(BTreeMap::from([("saved".into(), "1".into())]));
        menu.set("next", "2");
        let block = menu.block().unwrap();
        assert_eq!(block.len(), MENU_SIZE);
        assert!(block.starts_with(b"# GRUB Environment Block\nnext=2\nsaved=1\n###"));
        menu.set("next", "");
        assert!(
            menu.block()
                .unwrap()
                .starts_with(b"# GRUB Environment Block\nsaved=1\n#")
        );
        menu.set("long", &"x".repeat(MENU_SIZE));
        assert!(menu.block().is_none());
    }

    #[test]
    fn plans() {
        let package = |name: &str, content: &str, is_extra| Package {
            name: name.into(),
            content: content.into(),
            is_extra,
            files: vec!["l\tx\tbin/x".into()],
            ..Package::default()
        };
        let list = |all: &[Package]| {
            all.iter()
                .map(|one| (one.name.clone(), one.clone()))
                .collect()
        };
        let current = System {
            version: "1".into(),
            packages: list(&[
                package("same", "1", false),
                package("newer", "1", false),
                package("old", "1", false),
                package("extra", "1", true),
                package("own", "1", true),
            ]),
        };
        let source = server::Source {
            file: "f".into(),
            sum: String::new(),
            size: 10,
        };
        let offered = [
            package("same", "1", false),
            package("newer", "2", false),
            package("added", "1", false),
            package("extra", "2", true),
            package("not-wanted", "1", true),
        ];
        let offer = Offer {
            version: "2".into(),
            packages: offered
                .into_iter()
                .map(|one| (one.name.clone(), (one, source.clone())))
                .collect(),
        };
        let plan = plan(&current, &offer);
        assert_eq!(plan.fetched, ["added", "extra", "newer"]);
        assert_eq!((plan.download, plan.removed), (30, vec!["old".to_owned()]));
        let names: Vec<_> = plan.new.packages.keys().collect();
        assert_eq!(names, ["added", "extra", "newer", "own", "same"]);
    }
}
