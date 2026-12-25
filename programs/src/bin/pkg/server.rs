//! What a server offers: a list of packages with a signature, and the packages.
//!
//! The server does not have to be trusted, and neither has the way to it. The list says the sum of
//! each package, and only a list with a signature of a known key counts.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use graviola::signing::eddsa::{Ed25519SigningKey, Ed25519VerifyingKey};
use ristux_programs::describe;
use serde_json::{Value, json};

use super::{
    Result,
    store::{self, Package, System, from_hex, hex, is_name, is_version, order},
};

const SETTINGS: &str = "/etc/ristux/updates.conf";
/// The keys that came with the system, and those that somebody has added.
const KEYS: [&str; 2] = ["/usr/share/ristux/keys", "/etc/ristux/keys"];
/// The last list, for commands that work without the server.
pub const STATE: &str = "/var/lib/pkg";
const CACHE: &str = "/var/cache/pkg";
/// Signatures for something else do not count for a list.
const PURPOSE: &[u8] = b"ristux packages 1\n";
const PUBLIC: &str = "ristux-key";
const SECRET: &str = "ristux-secret-key";

/// Where a package is on the server.
#[derive(Clone, Debug)]
pub struct Source {
    pub file: String,
    pub sum: String,
    pub size: u64,
}

pub struct Offer {
    pub version: String,
    pub packages: BTreeMap<String, (Package, Source)>,
}

impl Offer {
    fn parse(text: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(text).ok()?;
        let word = |value: &Value, name: &str| Some(value.get(name)?.as_str()?.to_owned());
        let packages = value.get("packages")?.as_array()?.iter().map(|value| {
            let package = Package::from_json(value)?;
            let source = Source {
                file: word(value, "file").filter(|name| is_name(name))?,
                sum: word(value, "sum").filter(|sum| sum.len() == 64)?,
                size: value.get("packed")?.as_u64()?,
            };
            Some((package.name.clone(), (package, source)))
        });
        Some(Self {
            version: word(&value, "version").filter(|version| is_version(version))?,
            packages: packages.collect::<Option<_>>()?,
        })
    }

    /// The one that `pkg update` got last.
    pub fn known() -> Option<Self> {
        let text = fs::read(Path::new(STATE).join("index.json")).ok()?;
        Self::parse(&text)
    }

    /// Asks the server, and checks the answer.
    pub fn get() -> Result<Self> {
        let server = address()?;
        let keys = known_keys();
        if keys.is_empty() {
            return Err(format!(
                "there is no key for the server in {}",
                KEYS.join(" or ")
            ));
        }
        make_dir(STATE)?;
        let (new, new_signature) = (state("index.json.new"), state("index.json.sig.new"));
        download(&format!("{server}/index.json"), &new, false)?;
        download(&format!("{server}/index.json.sig"), &new_signature, false)?;
        let failed = |place: &Path, err| format!("{}: {}", place.display(), describe(&err));
        let text = fs::read(&new).map_err(|err| failed(&new, err))?;
        let signature = fs::read_to_string(&new_signature).unwrap_or_default();
        if !is_signed(&text, &signature, &keys) {
            return Err(format!(
                "the list of packages from {server} is not signed by a key that this computer knows"
            ));
        }
        let offer = Self::parse(&text).ok_or("the list of packages has mistakes")?;
        // Somebody between here and the server could show an old list, to keep a mistake alive.
        if let Some(old) = Self::known()
            && order(&offer.version) < order(&old.version)
        {
            return Err(format!(
                "the server offers {}, but it has already offered {}",
                offer.version, old.version
            ));
        }
        for (from, to) in [(new, "index.json"), (new_signature, "index.json.sig")] {
            fs::rename(&from, state(to)).map_err(|err| failed(&from, err))?;
        }
        Ok(offer)
    }
}

fn state(name: &str) -> PathBuf {
    Path::new(STATE).join(name)
}

pub fn make_dir(place: &str) -> Result<()> {
    fs::create_dir_all(place).map_err(|err| format!("{place}: {}", describe(&err)))
}

/// The value of a setting in `updates.conf`.
pub fn setting(name: &str) -> Option<String> {
    let text = fs::read_to_string(SETTINGS).ok()?;
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'));
    lines.find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == name).then(|| value.trim().trim_matches('"').to_owned())
    })
}

/// Whether somebody has chosen a server.
pub fn has_address() -> bool {
    setting("server").is_some_and(|server| !server.is_empty())
}

fn address() -> Result<String> {
    let server = setting("server").filter(|server| !server.is_empty());
    let server =
        server.ok_or_else(|| format!("no server is set; add 'server = ADDRESS' to {SETTINGS}"))?;
    Ok(server.trim_end_matches('/').to_owned())
}

fn known_keys() -> Vec<Vec<u8>> {
    let files = KEYS.iter().filter_map(|dir| fs::read_dir(dir).ok());
    let files = files.flatten().flatten().map(|entry| entry.path());
    let files = files.filter(|path| path.extension().is_some_and(|end| end == "pub"));
    let texts = files.filter_map(|path| fs::read_to_string(path).ok());
    texts
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| key_in(line, PUBLIC))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Reads a line such as `ristux-key 0123... name`.
fn key_in(line: &str, kind: &str) -> Option<Vec<u8>> {
    let mut words = line.split_whitespace();
    if words.next()? != kind {
        return None;
    }
    from_hex(words.next()?).filter(|key| key.len() == 32)
}

fn is_signed(text: &[u8], signature: &str, keys: &[Vec<u8>]) -> bool {
    let message = [PURPOSE, text].concat();
    let signatures: Vec<_> = signature
        .lines()
        .filter_map(|line| from_hex(line.trim()))
        .collect();
    keys.iter()
        .filter_map(|key| Ed25519VerifyingKey::from_bytes(key).ok())
        .any(|key| {
            signatures
                .iter()
                .any(|signature| key.verify(signature, &message).is_ok())
        })
}

fn download(address: &str, to: &Path, shows: bool) -> Result<()> {
    let shows = if shows && io::stderr().is_terminal() {
        "-#"
    } else {
        "-sS"
    };
    let mut command = Command::new("/bin/curl");
    command
        .args(["-fL", "--retry", "3", shows, "-o"])
        .arg(to)
        .arg(address);
    let status = command.stdin(Stdio::null()).status();
    match status
        .map_err(|err| format!("curl: {}", describe(&err)))?
        .success()
    {
        true => Ok(()),
        false => Err(format!("cannot get {address}")),
    }
}

/// Gets a package, unless it is already here.
pub fn fetch(package: &Package, source: &Source) -> Result<PathBuf> {
    make_dir(CACHE)?;
    let place = Path::new(CACHE).join(&source.file);
    let is_right = || store::sum_of_file(&place).is_ok_and(|sum| sum == source.sum);
    if is_right() {
        return Ok(place);
    }
    println!("Getting {} {}", package.name, package.version);
    download(&format!("{}/{}", address()?, source.file), &place, true)?;
    if !is_right() {
        let _ = fs::remove_file(&place);
        return Err(format!(
            "{} is damaged, or not what the list says",
            source.file
        ));
    }
    Ok(place)
}

/// Removes what was fetched.
pub fn forget_downloads() {
    let _ = fs::remove_dir_all(CACHE);
}

// The other side, which makes a server.

pub fn make_key(place: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |err| format!("{}: {}", place.display(), describe(&err));
    let key = Ed25519SigningKey::generate().map_err(|_| "cannot make a key")?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(place)
        .map_err(failed)?;
    let secret = format!("{SECRET} {}\n", hex(&key.as_seed()));
    io::Write::write_all(&mut file, secret.as_bytes()).map_err(failed)?;
    println!("{PUBLIC} {}", hex(&key.public_key().as_bytes()));
    Ok(())
}

fn read_secret(place: &Path) -> Result<Ed25519SigningKey> {
    let text = fs::read_to_string(place)
        .map_err(|err| format!("{}: {}", place.display(), describe(&err)))?;
    let seed = text.lines().find_map(|line| key_in(line, SECRET));
    seed.and_then(|seed| Ed25519SigningKey::from_bytes(&seed).ok())
        .ok_or_else(|| format!("{} has no secret key", place.display()))
}

/// Packs the packages of a system, and of others that people can add, and signs their list.
pub fn release(
    keys: &[PathBuf],
    from: &Path,
    extras: &[PathBuf],
    date: &str,
    out: &Path,
) -> Result<()> {
    let keys: Vec<_> = keys
        .iter()
        .map(|key| read_secret(key))
        .collect::<Result<_>>()?;
    let failed = |place: &Path, err| format!("{}: {}", place.display(), describe(&err));
    fs::create_dir_all(out).map_err(|err| failed(out, err))?;
    let system = System::read(&from.join("packages.json"))?;
    let mut all: Vec<(Package, PathBuf)> = Vec::new();
    for package in system.packages.values() {
        all.push((package.clone(), from.join(format!("{}.tar", package.name))));
    }
    for list in extras {
        let text = fs::read(list).map_err(|err| failed(list, err))?;
        let value = serde_json::from_slice(&text).ok();
        let mut package = value
            .as_ref()
            .and_then(Package::from_json)
            .ok_or_else(|| format!("{} does not describe a package", list.display()))?;
        package.is_extra = true;
        all.push((package, list.with_extension("tar")));
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(BTreeMap::new());
    let work = || -> Result<()> {
        while let Some((package, archive)) =
            all.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        {
            let file = format!("{}-{}.tar.xz", package.name, &package.content[..16]);
            let place = out.join(&file);
            // The name has the sum of the contents, so what is there is right.
            if !place.exists() {
                let data = fs::read(archive).map_err(|err| failed(archive, err))?;
                let packed = super::archive::compress(&data).map_err(|err| failed(archive, err))?;
                store::write_whole(&place, &packed, 0o644)?;
            }
            let size = fs::metadata(&place)
                .map_err(|err| failed(&place, err))?
                .len();
            let sum = store::sum_of_file(&place).map_err(|err| failed(&place, err))?;
            let mut value = Package {
                files: Vec::new(),
                ..package.clone()
            }
            .to_json();
            value["file"] = json!(file);
            value["sum"] = json!(sum);
            value["packed"] = json!(size);
            let mut results = results.lock().expect("no thread has failed");
            if results.insert(package.name.clone(), value).is_some() {
                return Err(format!("{} is there twice", package.name));
            }
        }
        Ok(())
    };
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    std::thread::scope(|scope| {
        let parts: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        parts
            .into_iter()
            .try_for_each(|part| part.join().unwrap_or(Err("a thread has failed".into())))
    })?;
    let packages: Vec<_> = results
        .into_inner()
        .expect("no thread has failed")
        .into_values()
        .collect();
    let count = packages.len();
    let index =
        json!({ "name": "ristux", "version": system.version, "date": date, "packages": packages });
    let text = format!("{index:#}\n");
    let message = [PURPOSE, text.as_bytes()].concat();
    let signatures: String = keys
        .iter()
        .map(|key| hex(&key.sign(&message)) + "\n")
        .collect();
    store::write_whole(&out.join("index.json"), text.as_bytes(), 0o644)?;
    store::write_whole(&out.join("index.json.sig"), signatures.as_bytes(), 0o644)?;
    println!(
        "Ristux {} with {count} packages is in {}",
        system.version,
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures() {
        let key = Ed25519SigningKey::generate().unwrap();
        let known = vec![key.public_key().as_bytes().to_vec()];
        let sign = |message: &[u8]| hex(&key.sign(message));
        let right = sign(&[PURPOSE, b"text"].concat());
        assert!(is_signed(b"text", &right, &known));
        assert!(is_signed(
            b"text",
            &format!("{}\n{right}\n", "00".repeat(64)),
            &known
        ));
        assert!(!is_signed(b"other", &right, &known));
        assert!(!is_signed(b"text", &sign(b"text"), &known));
        assert!(!is_signed(b"text", "", &known) && !is_signed(b"text", &right, &[]));
        let other = Ed25519SigningKey::generate()
            .unwrap()
            .public_key()
            .as_bytes()
            .to_vec();
        assert!(!is_signed(b"text", &right, &[other]));
    }

    #[test]
    fn offers() {
        let text = |file: &str, version: &str| {
            format!(
                r#"{{"version":"{version}","packages":[{{"name":"a","version":"1","content":"c","size":3,
               "file":"{file}","sum":"{}","packed":2}}]}}"#,
                "0".repeat(64)
            )
        };
        let offer = Offer::parse(text("a-1.tar.xz", "2026.12").as_bytes()).unwrap();
        assert_eq!(
            (offer.version.as_str(), offer.packages["a"].1.size),
            ("2026.12", 2)
        );
        assert!(Offer::parse(text("../a", "2026.12").as_bytes()).is_none());
        assert!(Offer::parse(text("a", "../..").as_bytes()).is_none());
    }
}
