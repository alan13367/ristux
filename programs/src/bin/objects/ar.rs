//! `ar` and `ranlib`, which keep files in archives, such as libraries.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::Path,
};

use ristux_programs::{args, dates, describe, path};

use crate::{
    Outcome,
    change::{archive, replace},
    elf::{Member, members},
};

const HELP: &str = "\
Usage: ar OPERATION[MODIFIER]... ARCHIVE [FILE]...
Keep files in an archive, such as a library.

Operations:
  r  put files into the archive, in the place of those with the same name
  q  put files at the end of the archive
  d  delete files from the archive
  t  list the files in the archive
  x  extract files, or all of them
  p  show the contents of files
  s  only make the index of symbols again, like `ranlib`

Modifiers:
  c  do not say that a new archive was made
  v  say what is done
  D, S, U, s, u are accepted. Archives always have an index of symbols, and never the times and
  owners of files.
";

/// How each file gets into an archive, so that the same files always give the same archive.
const MODE: u32 = 0o644;

struct Archive {
    members: Vec<Member>,
    contents: Vec<Vec<u8>>,
}

impl Archive {
    /// What cannot be read as a whole is an error, because writing it again would lose the rest.
    fn read(name: &[u8]) -> io::Result<Self> {
        let data = fs::read(path(name))?;
        let members = members(&data)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file format not recognized"))?;
        let contents = members
            .iter()
            .map(|it| data[it.start..it.start + it.size].to_vec())
            .collect();
        Ok(Self { members, contents })
    }

    fn write(&self, name: &[u8]) -> io::Result<()> {
        let data = archive(&self.members, &self.contents);
        let place = path(name);
        match place.exists() {
            true => replace(&place, &data, &place, false),
            false => fs::write(&place, data),
        }
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.members.iter().position(|it| it.name == name)
    }

    /// Returns whether there was one with this name, which is gone now.
    fn put(&mut self, member: Member, data: Vec<u8>, may_replace: bool) -> bool {
        let old = self.position(&member.name).filter(|_| may_replace);
        match old {
            Some(at) => {
                self.members[at] = member;
                self.contents[at] = data;
            }
            None => {
                self.members.push(member);
                self.contents.push(data);
            }
        }
        old.is_some()
    }
}

fn failure(name: &[u8], err: &io::Error) -> (u8, String) {
    let text = match err.kind() {
        io::ErrorKind::InvalidData => err.to_string(),
        _ => describe(err),
    };
    (1, format!("{}: {text}", String::from_utf8_lossy(name)))
}

pub fn ar() -> Outcome {
    let all = args::all();
    let Some(letters) = all.first() else {
        eprint!("{HELP}");
        return Ok(1);
    };
    match &letters[..] {
        b"--help" => {
            print!("{HELP}");
            return Ok(0);
        }
        b"--version" => {
            println!("ar (ristux) {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        _ => {}
    }
    let letters = letters.strip_prefix(b"-").unwrap_or(letters);
    let operations: Vec<u8> = letters
        .iter()
        .copied()
        .filter(|it| b"rqdtxp".contains(it))
        .collect();
    let operation = match operations[..] {
        [one] => one,
        [] if letters.contains(&b's') => b's',
        [] => return Err((1, "no operation specified".into())),
        _ => return Err((1, "two different operation options specified".into())),
    };
    if let Some(other) = letters.iter().find(|it| !b"rqdtxpscvDSUu".contains(it)) {
        return Err((1, format!("invalid option -- '{}'", char::from(*other))));
    }
    let Some(name) = all.get(1) else {
        return Err((1, "an archive is needed".into()));
    };
    let files = &all[2..];
    let is_verbose = letters.contains(&b'v');
    match operation {
        b'r' | b'q' => add(name, files, operation == b'r', letters.contains(&b'c'), is_verbose),
        b'd' => delete(name, files, is_verbose),
        b's' => index(name),
        _ => show(name, files, operation, is_verbose),
    }
}

fn add(
    name: &[u8],
    files: &[Vec<u8>],
    may_replace: bool,
    is_quiet: bool,
    is_verbose: bool,
) -> Outcome {
    let mut all = match Archive::read(name) {
        Ok(all) => all,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if !is_quiet {
                eprintln!("ar: creating {}", String::from_utf8_lossy(name));
            }
            Archive {
                members: Vec::new(),
                contents: Vec::new(),
            }
        }
        Err(err) => return Err(failure(name, &err)),
    };
    for file in files {
        let shown = String::from_utf8_lossy(file);
        let place = path(file);
        let own_name = place.file_name().and_then(OsStr::to_str);
        let Some(own_name) = own_name.filter(|it| !it.contains('\n')) else {
            return Err((1, format!("{shown}: this name cannot be in an archive")));
        };
        let data = fs::read(&place).map_err(|err| failure(file, &err))?;
        let member = Member {
            name: own_name.to_owned(),
            start: 0,
            size: data.len(),
            mode: MODE,
            time: 0,
            owners: (0, 0),
        };
        let was_there = all.put(member, data, may_replace);
        if is_verbose {
            println!("{} - {shown}", if was_there { 'r' } else { 'a' });
        }
    }
    all.write(name).map_err(|err| failure(name, &err))?;
    Ok(0)
}

fn delete(name: &[u8], files: &[Vec<u8>], is_verbose: bool) -> Outcome {
    let mut all = Archive::read(name).map_err(|err| failure(name, &err))?;
    for file in files {
        let wanted = String::from_utf8_lossy(file);
        if let Some(at) = all.position(&wanted) {
            all.members.remove(at);
            all.contents.remove(at);
            if is_verbose {
                println!("d - {wanted}");
            }
        } else if is_verbose {
            println!("No member named `{wanted}'");
        }
    }
    all.write(name).map_err(|err| failure(name, &err))?;
    Ok(0)
}

/// Makes the index of symbols again.
fn index(name: &[u8]) -> Outcome {
    let all = Archive::read(name).map_err(|err| failure(name, &err))?;
    all.write(name).map_err(|err| failure(name, &err))?;
    Ok(0)
}

fn show(name: &[u8], files: &[Vec<u8>], operation: u8, is_verbose: bool) -> Outcome {
    let all = Archive::read(name).map_err(|err| failure(name, &err))?;
    let mut status = 0;
    for file in files {
        let wanted = String::from_utf8_lossy(file);
        if all.position(&wanted).is_none() {
            eprintln!("no entry {wanted} in archive");
            status = 1;
        }
    }
    let mut output = io::stdout().lock();
    for (member, data) in all.members.iter().zip(&all.contents) {
        let own_name = member.name.as_str();
        if !files.is_empty() && !files.iter().any(|it| it == own_name.as_bytes()) {
            continue;
        }
        let result = match operation {
            b't' if is_verbose => writeln!(output, "{} {own_name}", details(member)),
            b't' => writeln!(output, "{own_name}"),
            b'p' => match is_verbose {
                true => write!(output, "\n<{own_name}>\n\n"),
                false => Ok(()),
            }
            .and_then(|()| output.write_all(data)),
            _ => {
                if is_verbose {
                    println!("x - {own_name}");
                }
                extract(member, data)
            }
        };
        result.map_err(|err| failure(own_name.as_bytes(), &err))?;
    }
    Ok(status)
}

/// Writes a file into this directory, and never into another one.
fn extract(member: &Member, data: &[u8]) -> io::Result<()> {
    let place = Path::new(&member.name);
    if place.file_name() != Some(OsStr::from_bytes(member.name.as_bytes())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "illegal name of a file in the archive",
        ));
    }
    let mut options = fs::File::options();
    options.write(true).create(true).truncate(true);
    options.mode(member.mode & 0o777);
    options.open(place)?.write_all(data)
}

/// Like `rw-r--r-- 0/0      4 Jan  1 00:00 1970`.
fn details(member: &Member) -> String {
    let rights: String = (0..9)
        .map(|bit| match member.mode & 0o400 >> bit {
            0 => '-',
            _ => ['r', 'w', 'x'][bit % 3],
        })
        .collect();
    let time = dates::format(
        b"%b %e %H:%M %Y",
        member.time,
        &dates::parts(member.time, false),
    );
    format!(
        "{rights} {}/{} {:>6} {}",
        member.owners.0,
        member.owners.1,
        member.size,
        String::from_utf8_lossy(&time)
    )
}

pub fn ranlib() -> Outcome {
    let mut files = args::all();
    files.retain(|it| !it.starts_with(b"-") || it == b"--help");
    if files.is_empty() || files[0] == b"--help" {
        println!("Usage: ranlib ARCHIVE...\nMake a new index for archives, the same as `ar s`.");
        return Ok(u8::from(files.is_empty()));
    }
    for file in &files {
        index(file)?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, data: &[u8]) -> Member {
        Member {
            name: name.into(),
            start: 0,
            size: data.len(),
            mode: MODE,
            time: 0,
            owners: (0, 0),
        }
    }

    #[test]
    fn archives_keep_everything() {
        let long = "a_name_that_does_not_fit_into_the_header.o";
        let mut all = Archive {
            members: Vec::new(),
            contents: Vec::new(),
        };
        assert!(!all.put(member(long, b"one"), b"one".to_vec(), true));
        assert!(!all.put(member("b.o", b"two!"), b"two!".to_vec(), true));
        assert!(all.put(member("b.o", b"three"), b"three".to_vec(), true));
        let data = archive(&all.members, &all.contents);
        let found = members(&data).unwrap();
        let shown: Vec<_> = found
            .iter()
            .map(|it| (it.name.as_str(), &data[it.start..it.start + it.size]))
            .collect();
        assert_eq!(shown, [(long, &b"one"[..]), ("b.o", b"three")]);

        // Damaged ones are errors, instead of archives with fewer files.
        assert!(members(b"text").is_none());
        assert!(members(&data[..data.len() - 4]).is_none());
        assert!(members(&[&data[..], b"more"].concat()).is_none());
        let mut broken = data.clone();
        broken[8 + 58] = b'x';
        assert!(members(&broken).is_none());
        assert_eq!(members(b"!<arch>\n").map(|it| it.len()), Some(0));
    }
}
