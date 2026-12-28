//! Which packages a system has, and which it could have.

use std::{collections::HashSet, fs, path::Path, process::Stdio};

use ristux_programs::describe;

use super::{Result, Wanted, fitting, sandbox, system};

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// One line about it.
    pub text: String,
}

/// The names that somebody has typed.
pub fn names(wanted: &Wanted) -> Result<Vec<String>> {
    if wanted.words.is_empty() {
        return Err("this needs the names of packages".into());
    }
    let names: Vec<String> = wanted.words.iter().map(|it| it.to_string_lossy().into()).collect();
    match names.iter().find(|name| name.is_empty() || name.starts_with('-')) {
        Some(name) => Err(format!("'{name}' is not the name of a package")),
        None => Ok(names),
    }
}

/// Splits `htop-3.5.3-r0` into name and version.
pub fn split(package: &str) -> (&str, &str) {
    // The version and the number of the package follow the name.
    match package.rmatch_indices('-').nth(1) {
        Some((at, _)) => (&package[..at], &package[at + 1..]),
        None => (package, ""),
    }
}

/// Reads the lists of both managers: parts with lines such as `P:htop` or `Package: htop`, and an
/// empty line after each.
fn parse(text: &str) -> Vec<Package> {
    let packages = text.split("\n\n").filter_map(|part| {
        let mut package = Package::default();
        for line in part.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key {
                "P" | "Package" => package.name = value.trim().into(),
                "V" | "Version" => package.version = value.trim().into(),
                "T" | "Description" => package.text = value.trim().into(),
                // One that was removed can leave its settings.
                "Status" if !value.trim().ends_with(" installed") => return None,
                _ => {}
            }
        }
        (!package.name.is_empty()).then_some(package)
    });
    packages.collect()
}

pub fn installed(root: &Path) -> Vec<Package> {
    let lists =
        ["lib/apk/db/installed", "usr/lib/apk/db/installed", "var/lib/dpkg/status"];
    let text = lists.iter().find_map(|list| fs::read(root.join(list)).ok());
    parse(&String::from_utf8_lossy(&text.unwrap_or_default()))
}

/// The names of those that came only because others need them, in the list of `apt`.
fn automatic(text: &str) -> HashSet<&str> {
    let parts = text.split("\n\n").filter(|part| part.contains("Auto-Installed: 1"));
    let names = parts.filter_map(|part| {
        part.lines().find_map(|line| line.strip_prefix("Package:")).map(str::trim)
    });
    names.collect()
}

/// Names in `/etc/apk/world` can have a version or a source, such as `nodejs>20` or `x@testing`.
fn world(text: &str) -> HashSet<&str> {
    let names = text.split_whitespace().filter(|word| !word.starts_with('!'));
    names.filter_map(|word| word.split(['<', '>', '=', '~', '@']).next()).collect()
}

pub fn list(wanted: &Wanted) -> Result<()> {
    let root = system(wanted)?;
    let mut packages = installed(&root);
    if let Ok(text) = fs::read_to_string(root.join("etc/apk/world")) {
        let wanted = world(&text);
        packages.retain(|it| wanted.contains(&*it.name));
    } else if let Ok(text) = fs::read_to_string(root.join("var/lib/apt/extended_states")) {
        let automatic = automatic(&text);
        packages.retain(|it| !automatic.contains(&*it.name));
    }
    packages.sort_by(|one, two| one.name.cmp(&two.name));
    for Package { name, version, text } in packages {
        println!("{name} {version} {text}");
    }
    Ok(())
}

/// Reads what the managers print when they search: `htop-3.5.3-r0 - Text` or `htop - Text`.
fn found(text: &str, has_version: bool) -> Vec<Package> {
    let packages = text.lines().filter_map(|line| {
        let (name, text) = line.split_once(" - ")?;
        let (name, version) = if has_version { split(name) } else { (name, "-") };
        Some(Package { name: name.into(), version: version.into(), text: text.trim().into() })
    });
    packages.collect()
}

/// The best ones first: those with this name, then those whose names begin with it, and so on.
fn rank(package: &Package, words: &[String]) -> (usize, usize) {
    let rank = |word: &String| match package.name.find(&**word) {
        Some(0) if package.name.len() == word.len() => 0,
        Some(0) => 1,
        Some(_) => 2,
        None => 3,
    };
    (words.iter().map(rank).sum(), package.name.len())
}

pub fn search(wanted: &Wanted) -> Result<()> {
    let words = names(wanted).map_err(|_| "this needs words to search for")?;
    let words: Vec<String> = words.iter().map(|word| word.to_lowercase()).collect();
    let root = system(wanted)?;
    let apk = "exec apk search -v -- \"$1\"";
    let script = fitting(&root, apk, "exec apt-cache search -- \"$1\"")?;
    let mut command = sandbox(&root, true);
    // The managers do not agree about several words, so they get only one.
    command.args(["--", "/bin/sh", "-c", script, "sh", &words[0]]).current_dir("/");
    let output = command.stderr(Stdio::inherit()).output();
    let output = output.map_err(|err| format!("sandbox: {}", describe(&err)))?;
    if !output.status.success() {
        return Err("the search did not work".into());
    }
    let mut packages = found(&String::from_utf8_lossy(&output.stdout), script == apk);
    packages.retain(|it| {
        let (name, text) = (it.name.to_lowercase(), it.text.to_lowercase());
        words.iter().all(|word| name.contains(&**word) || text.contains(&**word))
    });
    packages.sort_by_cached_key(|it| (rank(it, &words), it.name.clone()));
    let there: HashSet<String> = installed(&root).into_iter().map(|it| it.name).collect();
    for Package { name, version, text } in packages {
        let mark = if there.contains(&name) { "*" } else { " " };
        println!("{mark} {name} {version} {text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_read() {
        let apk = "C:Q1x=\nP:htop\nV:3.5.3-r0\nT:Shows: all\nF:usr/bin\n\nP:musl\nV:1\nT:C\n\n";
        let packages = parse(apk);
        assert_eq!((packages.len(), &*packages[0].text), (2, "Shows: all"));
        let dpkg = "Package: gone\nStatus: deinstall ok config-files\n\n\
                    Package: bash\nStatus: install ok installed\nVersion: 5.2-1\n\
                    Description: a shell\n It is long.\n";
        let packages = parse(dpkg);
        assert_eq!((packages.len(), &*packages[0].name, &*packages[0].text), (1, "bash", "a shell"));
        let states = "Package: a\nAuto-Installed: 1\n\nPackage: b\nAuto-Installed: 0\n";
        assert_eq!(automatic(states), HashSet::from(["a"]));
        assert_eq!(world("a\nb>=2 !c d@edge\n"), HashSet::from(["a", "b", "d"]));
    }

    #[test]
    fn the_best_ones_come_first() {
        let text = "xtop-doc-1-r0 - About top\nhtop-doc-3.5.3-r0 - Papers\n\
                    htop-3.5.3-r0 - Processes - all\nWARNING: x\n";
        let mut packages = found(text, true);
        packages.sort_by_key(|it| rank(it, &["htop".into()]));
        let names: Vec<&str> = packages.iter().map(|it| &*it.name).collect();
        assert_eq!(names, ["htop", "htop-doc", "xtop-doc"]);
        assert_eq!((&*packages[0].version, &*packages[0].text), ("3.5.3-r0", "Processes - all"));
        assert_eq!(split("x"), ("x", ""));
    }
}
