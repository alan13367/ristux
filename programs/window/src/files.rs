//! Names of files as programs tell them each other: addresses in lines, as in RFC 2483.

use std::{
    ffi::OsString,
    fmt::Write,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

pub fn to_addresses(paths: &[PathBuf]) -> String {
    let mut text = String::new();
    for path in paths {
        text.push_str("file://");
        for byte in path.as_os_str().as_bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                    text.push(char::from(*byte));
                }
                byte => {
                    let _ = write!(text, "%{byte:02X}");
                }
            }
        }
        text.push_str("\r\n");
    }
    text
}

/// Only files of this computer have a path.
pub fn from_addresses(text: &str) -> Vec<PathBuf> {
    let lines = text.lines().map(str::trim);
    lines.filter_map(from_address).collect()
}

fn from_address(line: &str) -> Option<PathBuf> {
    let rest = line.strip_prefix("file:")?;
    let path = match rest.strip_prefix("//") {
        Some(rest) => rest.strip_prefix("localhost").unwrap_or(rest),
        None => rest,
    };
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let [first, others @ ..] = rest {
        rest = others;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let digit = |at: usize| char::from(*others.get(at)?).to_digit(16);
        bytes.push((digit(0)? * 16 + digit(1)?) as u8);
        rest = &others[2..];
    }
    let is_path = bytes.starts_with(b"/") && !bytes.contains(&0);
    is_path.then(|| OsString::from_vec(bytes).into())
}

/// How a shell has to read it to get the path, with a space after each.
pub fn for_shell(paths: &[PathBuf]) -> String {
    let word = |path: &PathBuf| {
        let path = path.to_string_lossy();
        let is_plain = |it: char| it.is_alphanumeric() || "/-._~+:@%,=".contains(it);
        match path.chars().all(is_plain) {
            true => format!("{path} "),
            false => format!("'{}' ", path.replace('\'', "'\\''")),
        }
    };
    paths.iter().map(word).collect()
}

/// The paths as text, for programs that know nothing about files.
pub fn to_lines(paths: &[PathBuf]) -> String {
    let paths: Vec<_> = paths
        .iter()
        .map(|path| Path::to_string_lossy(path))
        .collect();
    paths.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_survive_the_way() {
        let odd = OsString::from_vec(b"/a b/\xff%41\n\xc3\xb1".to_vec());
        let paths = [PathBuf::from("/home/ana/x-1.txt"), odd.into()];
        let text = to_addresses(&paths);
        assert_eq!(
            text,
            "file:///home/ana/x-1.txt\r\nfile:///a%20b/%FF%2541%0A%C3%B1\r\n"
        );
        assert_eq!(from_addresses(&text), paths);
    }

    #[test]
    fn only_files_of_this_computer_count() {
        let text = "# a comment\nfile://localhost/a\nfile:/b\nfile://other/c\n\
                    https://example.org/d\nfile:///%4\nfile:///%00\nfile:///%é\nfile:\n";
        assert_eq!(from_addresses(text), [Path::new("/a"), Path::new("/b")]);
    }

    #[test]
    fn a_shell_reads_the_same_path() {
        let paths = ["/a/b.txt", "/it's $HOME", "/ñ"].map(PathBuf::from);
        assert_eq!(for_shell(&paths), "/a/b.txt '/it'\\''s $HOME' /ñ ");
    }
}
