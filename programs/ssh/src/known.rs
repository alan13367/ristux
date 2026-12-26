//! `known_hosts`: which computers one has met before, and their keys.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use sha1::{Digest, Sha1};

use crate::{
    config,
    keys::PublicKey,
    wire::{from_base64, to_base64},
};

/// How a computer is called in the file.
pub fn name_of(host: &str, port: u16) -> String {
    let host = host.to_lowercase();
    if port == 22 {
        host
    } else {
        format!("[{host}]:{port}")
    }
}

/// Names can be hidden, so that somebody who gets the file does not learn them.
fn hide(name: &str, salt: &[u8]) -> Vec<u8> {
    let mut block = [0u8; 64];
    block[..salt.len().min(64)].copy_from_slice(&salt[..salt.len().min(64)]);
    let part = |change: u8, data: &[u8]| {
        let mut hash = Sha1::new();
        hash.update(block.map(|byte| byte ^ change));
        hash.update(data);
        hash.finalize().to_vec()
    };
    part(0x5c, &part(0x36, name.as_bytes()))
}

fn is_about(names: &str, name: &str) -> bool {
    if let Some(hidden) = names.strip_prefix("|1|") {
        let parts = hidden.split_once('|');
        let parts = parts.and_then(|(salt, hash)| Some((from_base64(salt)?, from_base64(hash)?)));
        return parts.is_some_and(|(salt, hash)| hide(name, &salt) == hash);
    }
    config::fits_one(names.split(','), name)
}

/// A line that has a key for some computer.
pub struct Entry {
    pub path: PathBuf,
    pub line: usize,
    pub key: PublicKey,
    pub is_revoked: bool,
}

/// All lines about a computer.
pub fn find(paths: &[PathBuf], name: &str) -> Vec<Entry> {
    let mut found = Vec::new();
    for path in paths {
        let Ok(text) = fs::read(path) else {
            continue;
        };
        for (at, line) in String::from_utf8_lossy(&text).lines().enumerate() {
            let mut words = line.split_whitespace().peekable();
            let marker = words.next_if(|word| word.starts_with('@'));
            if marker.is_some_and(|marker| marker != "@revoked") {
                continue;
            }
            let (Some(names), Some(kind), Some(data)) = (words.next(), words.next(), words.next())
            else {
                continue;
            };
            if names.starts_with('#') || !is_about(names, name) {
                continue;
            }
            if let Some(key) = PublicKey::from_text(kind, data) {
                found.push(Entry {
                    path: path.clone(),
                    line: at + 1,
                    key,
                    is_revoked: marker.is_some(),
                });
            }
        }
    }
    found
}

pub fn add(path: &Path, name: &str, key: &PublicKey, hides: bool) -> io::Result<()> {
    if let Some(directory) = path.parent().filter(|directory| !directory.exists()) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
    }
    let mut names = name.to_owned();
    if hides {
        let salt: [u8; 20] =
            crate::wire::random().map_err(|_| io::Error::other("no random numbers"))?;
        names = format!("|1|{}|{}", to_base64(&salt), to_base64(&hide(name, &salt)));
    }
    let mut file = File::options()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    // The last line may have no end.
    let text = fs::read(path).unwrap_or_default();
    let end = if text.last().is_some_and(|byte| *byte != b'\n') {
        "\n"
    } else {
        ""
    };
    file.write_all(format!("{end}{names} {}\n", key.text()).as_bytes())
}

/// Removes the lines about a computer, and keeps the old file. Returns how many there were.
pub fn remove(path: &Path, name: &str) -> io::Result<usize> {
    let text = String::from_utf8_lossy(&fs::read(path)?).into_owned();
    let is_other = |line: &&str| {
        let names = line.split_whitespace().find(|word| !word.starts_with('@'));
        names.is_none_or(|names| names.starts_with('#') || !is_about(names, name))
    };
    let kept: Vec<_> = text.lines().filter(is_other).collect();
    let removed = text.lines().count() - kept.len();
    if removed > 0 {
        let with = |end: &str| PathBuf::from(format!("{}{end}", path.display()));
        fs::copy(path, with(".old"))?;
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(with(".new"))?;
        kept.iter().try_for_each(|line| writeln!(file, "{line}"))?;
        fs::rename(with(".new"), path)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::PrivateKey;

    #[test]
    fn computers_are_found_again() {
        let directory = std::env::temp_dir().join(format!("ristux-known-{}", std::process::id()));
        let path = directory.join("deep/known_hosts");
        let key = PrivateKey::generate("").unwrap().public.clone();
        let find_one = |name: &str| find(std::slice::from_ref(&path), name).len();
        add(&path, &name_of("Example.org", 22), &key, false).unwrap();
        add(&path, &name_of("example.org", 2222), &key, true).unwrap();
        fs::write(
            &path,
            format!(
                "{}@revoked * {}",
                fs::read_to_string(&path).unwrap(),
                key.text()
            ),
        )
        .unwrap();
        assert_eq!(find_one("example.org"), 2);
        assert_eq!(find_one("[example.org]:2222"), 2);
        let other = find(std::slice::from_ref(&path), "other");
        assert!(other.len() == 1 && other[0].is_revoked && other[0].line == 3);
        assert_eq!(remove(&path, "[example.org]:2222").unwrap(), 2);
        assert_eq!(
            (find_one("[example.org]:2222"), find_one("example.org")),
            (0, 1)
        );
        assert_eq!(remove(&path, "nobody").unwrap(), 0);
        fs::remove_dir_all(directory).unwrap();
    }

    /// From the file of an OpenSSH.
    #[test]
    fn hidden_names() {
        let names = "|1|F1E1KeoE/eEWhi10WpGv4OdiO6Y=|3988QV0VE8wmZL7suNrYQLITLCg=";
        assert!(is_about(names, "192.168.1.61") && !is_about(names, "192.168.1.62"));
    }
}
