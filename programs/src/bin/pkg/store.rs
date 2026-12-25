//! The versions of the system on this computer, and which packages each has.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
};

use graviola::hashing::{Hash, HashContext, Sha256};
use ristux_programs::describe;
use serde_json::{Value, json};

use super::Result;

/// Has a directory for each version, and `current`, which leads to one.
pub const SYSTEM: &str = "/system";
/// Below a version.
const LIST: &str = "usr/share/pkg/packages.json";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// The sum of the sorted lines in `files`.
    pub content: String,
    pub size: u64,
    pub needs: Vec<String>,
    pub about: String,
    /// Somebody asked for it, while all others belong to the system.
    pub is_extra: bool,
    /// `f MODE SUM PATH` or `l TARGET PATH`, with tabs. `tools/packages.rs` makes the same.
    pub files: Vec<String>,
}

pub enum Kind<'a> {
    File { mode: u32, sum: &'a str },
    Link(&'a str),
}

/// Reads a line of `Package::files`. Paths stay below the version.
pub fn parse(line: &str) -> Option<(Kind<'_>, &str)> {
    let (kind, rest) = line.split_once('\t')?;
    let (kind, path) = match kind {
        "f" => {
            let (mode, rest) = rest.split_once('\t')?;
            let mode = u32::from_str_radix(mode, 8).ok()?;
            let (sum, path) = rest.split_once('\t')?;
            (Kind::File { mode, sum }, path)
        }
        "l" => {
            let (target, path) = rest.split_once('\t')?;
            (Kind::Link(target), path)
        }
        _ => return None,
    };
    is_safe(path).then_some((kind, path))
}

/// Whether a path cannot lead out of the directory where it is used.
pub fn is_safe(path: &str) -> bool {
    !path.is_empty() && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn word(value: &Value, name: &str) -> Option<String> {
    Some(value.get(name)?.as_str()?.to_owned())
}

fn words(value: &Value, name: &str) -> Vec<String> {
    let list = value.get(name).and_then(Value::as_array);
    let list = list.into_iter().flatten();
    list.filter_map(|word| Some(word.as_str()?.to_owned()))
        .collect()
}

impl Package {
    pub fn from_json(value: &Value) -> Option<Self> {
        let name = word(value, "name")?;
        is_name(&name).then_some(())?;
        Some(Self {
            name,
            version: word(value, "version")?,
            content: word(value, "content")?,
            size: value.get("size")?.as_u64()?,
            needs: words(value, "needs"),
            about: word(value, "about").unwrap_or_default(),
            is_extra: value.get("extra").and_then(Value::as_bool).unwrap_or(false),
            files: words(value, "files"),
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "name": self.name,
            "version": self.version,
            "content": self.content,
            "size": self.size,
            "needs": self.needs,
        });
        if !self.about.is_empty() {
            value["about"] = json!(self.about);
        }
        if self.is_extra {
            value["extra"] = json!(true);
        }
        if !self.files.is_empty() {
            value["files"] = json!(self.files);
        }
        value
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.iter().filter_map(|line| Some(parse(line)?.1))
    }
}

/// Names of packages are also names of files.
pub fn is_name(name: &str) -> bool {
    let is_valid = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte);
    name.starts_with(|first: char| first.is_ascii_alphanumeric()) && name.bytes().all(is_valid)
}

/// The numbers in a version, so that 2026.12 is newer than 2026.9.
pub fn order(version: &str) -> Vec<u64> {
    let parts = version.split(|letter: char| !letter.is_ascii_digit());
    parts.filter_map(|part| part.parse().ok()).collect()
}

pub fn is_version(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_digit())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
}

#[derive(Clone, Debug)]
pub struct System {
    pub version: String,
    pub packages: BTreeMap<String, Package>,
}

impl System {
    pub fn dir(version: &str) -> PathBuf {
        Path::new(SYSTEM).join(version)
    }

    pub fn load(version: &str) -> Result<Self> {
        Self::read(&Self::dir(version).join(LIST))
    }

    pub fn read(place: &Path) -> Result<Self> {
        let failed = |why: &str| format!("{}: {why}", place.display());
        let text = fs::read(place).map_err(|err| failed(&describe(&err)))?;
        let value: Value = serde_json::from_slice(&text).map_err(|_| failed("is damaged"))?;
        let list = value.get("packages").and_then(Value::as_array);
        let packages = list
            .ok_or_else(|| failed("has no packages"))?
            .iter()
            .map(|value| Package::from_json(value).map(|package| (package.name.clone(), package)))
            .collect::<Option<_>>()
            .ok_or_else(|| failed("is damaged"))?;
        let version = word(&value, "version").filter(|version| is_version(version));
        Ok(Self {
            version: version.ok_or_else(|| failed("has no version"))?,
            packages,
        })
    }

    pub fn to_json(&self) -> Value {
        let packages: Vec<_> = self.packages.values().map(Package::to_json).collect();
        json!({ "version": self.version, "packages": packages })
    }

    /// Writes the list of packages, so that there is always a whole one.
    pub fn save(&self, dir: &Path) -> Result<()> {
        let place = dir.join(LIST);
        if let Some(above) = place.parent() {
            fs::create_dir_all(above)
                .map_err(|err| format!("{}: {}", above.display(), describe(&err)))?;
        }
        write_whole(&place, format!("{}\n", self.to_json()).as_bytes(), 0o644)
    }

    /// The version whose programs run.
    pub fn current() -> Result<String> {
        let link = Path::new(SYSTEM).join("current");
        let target = fs::read_link(&link).map_err(|_| {
            "this system has no versions; it was installed before there were updates".to_owned()
        })?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// All complete versions here, the newest last.
    pub fn all() -> Vec<String> {
        let entries = fs::read_dir(SYSTEM).into_iter().flatten().flatten();
        let names = entries.filter_map(|entry| entry.file_name().into_string().ok());
        let mut found: Vec<_> = names
            .filter(|name| is_version(name) && Self::dir(name).join(LIST).exists())
            .collect();
        found.sort_by_key(|version| order(version));
        found
    }
}

/// Replaces a file in one step.
pub fn write_whole(place: &Path, data: &[u8], mode: u32) -> Result<()> {
    let failed = |err: io::Error| format!("{}: {}", place.display(), describe(&err));
    let mut name = place.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    fs::write(&new, data).map_err(failed)?;
    fs::set_permissions(&new, fs::Permissions::from_mode(mode)).map_err(failed)?;
    File::open(&new)
        .and_then(|file| file.sync_all())
        .map_err(failed)?;
    fs::rename(&new, place).map_err(failed)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

pub fn sum(data: &[u8]) -> String {
    hex(Sha256::hash(data).as_ref())
}

pub fn sum_of_file(place: &Path) -> io::Result<String> {
    let mut file = File::open(place)?;
    let mut sum = Sha256::new();
    let mut buffer = vec![0; 256 << 10];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hex(sum.finish().as_ref())),
            count => sum.update(&buffer[..count]),
        }
    }
}

/// What `Package::content` has to be.
pub fn content(files: &[String]) -> String {
    sum((files.join("\n") + "\n").as_bytes())
}

/// The line that describes a file as it is now.
pub fn line_of(dir: &Path, path: &str) -> io::Result<String> {
    let place = dir.join(path);
    let data = fs::symlink_metadata(&place)?;
    if data.is_symlink() {
        let target = fs::read_link(&place)?;
        let target = String::from_utf8_lossy(target.as_os_str().as_bytes()).into_owned();
        return Ok(format!("l\t{target}\t{path}"));
    }
    if !data.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let mode = data.permissions().mode() & 0o7777;
    Ok(format!("f\t{mode:o}\t{}\t{path}", sum_of_file(&place)?))
}

/// Puts a file of another version into a new one. Both have the same one then, so it takes no room.
pub fn share(from: &Path, to: &Path, line: &str) -> io::Result<()> {
    let (kind, path) = parse(line).ok_or_else(|| io::Error::other("a damaged list of files"))?;
    let place = to.join(path);
    if let Some(above) = place.parent() {
        fs::create_dir_all(above)?;
    }
    match kind {
        Kind::Link(target) => symlink(target, place),
        Kind::File { mode, .. } => match fs::hard_link(from.join(path), &place) {
            // A file has a limited number of names.
            Err(err) if err.raw_os_error() == Some(libc::EMLINK) => {
                fs::copy(from.join(path), &place)?;
                fs::set_permissions(&place, fs::Permissions::from_mode(mode))
            }
            result => result,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(order("2026.12") > order("2026.9"));
        assert!(order("2026.12.1") > order("2026.12"));
        assert!(is_version("2026.12") && !is_version("current") && !is_version("1/2"));
    }

    #[test]
    fn lines() {
        let (kind, path) = parse("f\t4755\tabc\tbin/su").unwrap();
        assert!(
            matches!(
                kind,
                Kind::File {
                    mode: 0o4755,
                    sum: "abc"
                }
            ) && path == "bin/su"
        );
        assert!(matches!(
            parse("l\ta b\tbin/x y"),
            Some((Kind::Link("a b"), "bin/x y"))
        ));
        for bad in [
            "f\t644\tabc\t../etc/shadow",
            "f\t644\tabc\t/bin/ls",
            "l\tx\tbin//ls",
            "x\ta\tb",
        ] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn sums() {
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(sum(b""), empty);
        assert_eq!(hex(&from_hex(empty).unwrap()), empty);
        assert!(from_hex("abc").is_none() && from_hex("zz").is_none());
    }
}
