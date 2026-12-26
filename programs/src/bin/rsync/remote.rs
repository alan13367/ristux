//! The way to the other side: a program behind SSH, or a server that waits for connections.

use std::{
    io::{self, Write},
    net::TcpStream,
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
};

use crate::{
    Failure, filter,
    options::Options,
    report,
    sums::Md5,
    wire::{In, Out, VERSION},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Host {
    pub user: Option<String>,
    pub name: String,
    pub port: Option<u16>,
    /// Whether it has a server of its own, without SSH.
    pub is_daemon: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Route {
    Here,
    To(Host, Vec<u8>),
    From(Host, Vec<Vec<u8>>),
}

pub struct Link {
    pub input: In,
    pub out: Out,
    pub child: Option<Child>,
    pub knows_version: bool,
    pub host: String,
}

fn host_of(text: &[u8], is_daemon: bool) -> Option<Host> {
    let text = std::str::from_utf8(text).ok()?;
    let (user, name) = match text.rsplit_once('@') {
        Some((user, name)) => (Some(user.to_owned()), name),
        None => (None, text),
    };
    // An address of IPv6 is in brackets, because it has colons itself.
    let (name, port) = match name.strip_prefix('[') {
        Some(rest) => {
            let (name, port) = rest.split_once(']')?;
            (name, port.strip_prefix(':'))
        }
        None => name
            .split_once(':')
            .map_or((name, None), |(name, port)| (name, Some(port))),
    };
    let port = port.map(str::parse).transpose().ok()?;
    // Such a name would be an option of `ssh`.
    (!name.is_empty() && !name.starts_with('-')).then(|| Host {
        user,
        name: name.to_owned(),
        port,
        is_daemon,
    })
}

/// The host and the path in it, unless this is a path here.
fn parse(text: &[u8]) -> Option<(Host, Vec<u8>)> {
    if text.len() >= 8 && text[..8].eq_ignore_ascii_case(b"rsync://") {
        let rest = &text[8..];
        let end = rest
            .iter()
            .position(|byte| *byte == b'/')
            .unwrap_or(rest.len());
        let path = rest.get(end + 1..).unwrap_or_default();
        return Some((host_of(&rest[..end], true)?, path.to_vec()));
    }
    let start = match text.iter().position(|byte| *byte == b'[') {
        Some(at) if at == 0 || text[at - 1] == b'@' => {
            at + text[at..].iter().position(|byte| *byte == b']')?
        }
        _ => 0,
    };
    let at = start + text[start..].iter().position(|byte| *byte == b':')?;
    if text[..at].contains(&b'/') {
        return None;
    }
    let path = &text[at + 1..];
    match path.strip_prefix(b":") {
        Some(path) => Some((host_of(&text[..at], true)?, path.to_vec())),
        None => Some((host_of(&text[..at], false)?, path.to_vec())),
    }
}

impl Route {
    pub fn find(sources: &[Vec<u8>], dest: Option<&[u8]>) -> Result<Self, String> {
        let places: Vec<_> = sources.iter().map(|source| parse(source)).collect();
        if let Some((host, path)) = dest.and_then(parse) {
            if places.iter().any(Option::is_some) {
                return Err("The source and destination cannot both be remote.".into());
            }
            return Ok(Self::To(host, path));
        }
        let Some(Some((host, _))) = places.first() else {
            // The other names would be files with a colon.
            return match places.iter().any(Option::is_some) {
                true => Err("All source args must come from the same machine.".into()),
                false => Ok(Self::Here),
            };
        };
        let host = host.clone();
        let mut paths = Vec::new();
        for (place, source) in places.into_iter().zip(sources) {
            match place {
                Some((other, path)) if other == host => paths.push(path),
                // `host:a :b` has the same host twice.
                None if source.starts_with(b":") => {
                    let start = if host.is_daemon { 2 } else { 1 };
                    paths.push(source.get(start..).unwrap_or_default().to_vec());
                }
                _ => return Err("All source args must come from the same machine.".into()),
            }
        }
        Ok(Self::From(host, paths))
    }
}

/// A word for the shell at the other side. The one there finds the files for patterns in paths.
fn quoted(word: &[u8], is_path: bool) -> Vec<u8> {
    let mut text = Vec::new();
    for (at, byte) in word.iter().enumerate() {
        let is_special = match byte {
            b'*' | b'?' | b'[' | b']' => !is_path,
            b'~' => at == 0 && !is_path,
            b'\\' => {
                !(is_path
                    && word
                        .get(at + 1)
                        .is_some_and(|next| b"*?[]\\".contains(next)))
            }
            byte => b" \t\n\"'`$&;|<>(){}!#".contains(byte),
        };
        if *byte == b'\n' {
            // After a backslash, the shell would leave it out.
            text.extend(b"'\n'");
            continue;
        }
        if is_special {
            text.push(b'\\');
        }
        text.push(*byte);
    }
    if text.is_empty() {
        b"''".to_vec()
    } else {
        text
    }
}

/// The words of `--rsh`, which can have quotes.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for letter in text.chars() {
        match (quote, letter) {
            (Some(open), letter) if open == letter => quote = None,
            (None, '\'' | '"') => {
                quote = Some(letter);
                word.get_or_insert_default();
            }
            (None, ' ' | '\t') => words.extend(word.take()),
            (_, letter) => word.get_or_insert_default().push(letter),
        }
    }
    words.extend(word);
    words
}

/// Connects to the other side, and starts it there. `is_sender` is what this side is.
pub fn connect(
    host: &Host,
    options: &Options,
    is_sender: bool,
    paths: &[Vec<u8>],
) -> Result<Link, Failure> {
    let mut arguments = options.for_server(!is_sender);
    if let Some(list) = options.files_from.as_ref().filter(|_| !is_sender) {
        let list = list.strip_prefix(b":").unwrap_or(b"-");
        arguments.push([b"--files-from=", list].concat());
        if list == b"-" || options.from0 {
            arguments.push(b"--from0".to_vec());
        }
    }
    if host.is_daemon {
        return call(host, options, arguments, paths);
    }
    let shell = options
        .shell
        .clone()
        .or_else(|| std::env::var("RSYNC_RSH").ok());
    let shell = words(&shell.unwrap_or_else(|| "ssh".into()));
    let Some((program, own)) = shell.split_first() else {
        return Err(Failure::new(1, "--rsh names no program"));
    };
    let mut command = Command::new(program);
    command.args(own);
    if let Some(user) = &host.user {
        command.arg("-l").arg(user);
    }
    command.arg(&host.name);
    command.arg(options.path_there.as_deref().unwrap_or("rsync"));
    use std::os::unix::ffi::OsStrExt;
    let add = |command: &mut Command, word: &[u8]| {
        command.arg(std::ffi::OsStr::from_bytes(word));
    };
    let mut rest = Vec::new();
    for word in arguments {
        add(&mut command, &quoted(&word, false));
    }
    if options.secluded {
        // No shell changes these, and nobody else can see them.
        rest = vec![b"rsync".to_vec(), b".".to_vec()];
        rest.extend(paths.iter().map(|path| {
            if path.is_empty() {
                b".".to_vec()
            } else {
                path.clone()
            }
        }));
    } else {
        add(&mut command, b".");
        for path in paths {
            let path = match &path[..] {
                b"" => b".".to_vec(),
                // It is a path, and not an option.
                [b'-', ..] => [b"./", &path[..]].concat(),
                path => path.to_vec(),
            };
            add(
                &mut command,
                &if options.old_args {
                    path
                } else {
                    quoted(&path, true)
                },
            );
        }
    }
    let child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let mut child = child.map_err(|err| {
        Failure::new(
            14,
            format!("Failed to exec {program}: {}", report::described(&err)),
        )
    })?;
    let (Some(input), Some(out)) = (child.stdout.take(), child.stdin.take()) else {
        return Err(Failure::new(14, "the other side has no input"));
    };
    let mut out = Out::new(out);
    if !rest.is_empty() {
        for word in rest {
            out.put(&[&word[..], b"\0"].concat())?;
        }
        out.byte(0)?;
    }
    Ok(Link {
        input: In::new(OwnedFd::from(input)),
        out,
        child: Some(child),
        knows_version: false,
        host: host.name.clone(),
    })
}

fn line(input: &mut In) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        match input.byte()? {
            b'\n' => return Ok(String::from_utf8_lossy(&line).into_owned()),
            _ if line.len() > 4096 => {
                return Err(crate::wire::wrong("a line of the server is too long"));
            }
            byte => line.push(byte),
        }
    }
}

/// Greets a server, and names the module that it should open.
fn open(host: &Host, module: &str) -> Result<(In, TcpStream), Failure> {
    let port = host.port.unwrap_or(873);
    let socket = TcpStream::connect((&*host.name, port));
    let mut socket = socket.map_err(|err| {
        Failure::new(
            10,
            format!(
                "failed to connect to {} port {port}: {}",
                host.name,
                report::described(&err)
            ),
        )
    })?;
    let mut input = In::new(OwnedFd::from(socket.try_clone()?));
    socket.write_all(format!("@RSYNCD: {VERSION}.0 md5\n").as_bytes())?;
    let hello = line(&mut input)?;
    let version = hello
        .strip_prefix("@RSYNCD: ")
        .and_then(|rest| rest.split(['.', ' ']).next()?.parse::<i32>().ok());
    if version.is_none_or(|version| version < VERSION) {
        return Err(Failure::new(
            2,
            format!(
                "the server is too old, or none for rsync: {}",
                report::name(hello.as_bytes())
            ),
        ));
    }
    socket.write_all(format!("{module}\n").as_bytes())?;
    Ok((input, socket))
}

/// Shows what a server has.
pub fn list_modules(host: &Host) -> Result<(), Failure> {
    let (mut input, _socket) = open(host, "#list")?;
    loop {
        let line = line(&mut input)?;
        if line == "@RSYNCD: EXIT" {
            return Ok(());
        }
        if line.starts_with("@ERROR") {
            return Err(Failure::new(5, line));
        }
        report::info([&report::shown(line.as_bytes())[..], b"\n"].concat());
    }
}

/// Six bits a letter, without anything at the end.
fn letters(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let count = (data.len() * 8).div_ceil(6);
    let bit = |at: usize| {
        data.get(at / 8)
            .is_some_and(|byte| byte >> (7 - at % 8) & 1 == 1)
    };
    (0..count)
        .map(|index| {
            let value = (0..6).fold(0, |value, step| {
                value << 1 | usize::from(bit(index * 6 + step))
            });
            LETTERS[value] as char
        })
        .collect()
}

fn password(options: &Options) -> Result<String, Failure> {
    if let Some(file) = &options.password_file {
        let lines = filter::read_list(file, false).map_err(|text| Failure::new(1, text))?;
        let first = lines
            .first()
            .map(|line| String::from_utf8_lossy(line).into_owned());
        return first.ok_or_else(|| Failure::new(1, "the file with the password is empty"));
    }
    std::env::var("RSYNC_PASSWORD").map_err(|_| {
        Failure::new(5, "the server wants a password: put it into a file for --password-file, or into RSYNC_PASSWORD")
    })
}

fn call(
    host: &Host,
    options: &Options,
    mut arguments: Vec<Vec<u8>>,
    paths: &[Vec<u8>],
) -> Result<Link, Failure> {
    let host = Host {
        port: host.port.or(options.port),
        ..host.clone()
    };
    let module = paths
        .first()
        .and_then(|path| path.split(|byte| *byte == b'/').next())
        .unwrap_or_default();
    let module = String::from_utf8_lossy(module).into_owned();
    let (mut input, mut socket) = open(&host, &module)?;
    loop {
        let line = line(&mut input)?;
        if line == "@RSYNCD: OK" {
            break;
        }
        if let Some(challenge) = line.strip_prefix("@RSYNCD: AUTHREQD ") {
            let user = host
                .user
                .clone()
                .or_else(|| std::env::var("USER").ok())
                .unwrap_or_else(|| "nobody".into());
            let sum = Md5::of(&[password(options)?.as_bytes(), challenge.as_bytes()].concat());
            socket.write_all(format!("{user} {}\n", letters(&sum)).as_bytes())?;
        } else if line.starts_with("@ERROR") || line == "@RSYNCD: EXIT" {
            return Err(Failure::new(5, line));
        } else {
            report::info([&report::shown(line.as_bytes())[..], b"\n"].concat());
        }
    }
    let mut out = Out::new(socket);
    arguments.push(b".".to_vec());
    arguments.extend(paths.iter().cloned());
    for word in arguments {
        out.put(&[&word[..], b"\0"].concat())?;
    }
    out.byte(0)?;
    out.flush()?;
    Ok(Link {
        input,
        out,
        child: None,
        knows_version: true,
        host: host.name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let host = |user: Option<&str>, name: &str, port, is_daemon| Host {
            user: user.map(str::to_owned),
            name: name.into(),
            port,
            is_daemon,
        };
        for (text, wanted) in [
            ("a/b:c", None),
            ("./a:b", None),
            ("plain", None),
            (
                "me@pc:dir/x",
                Some((host(Some("me"), "pc", None, false), "dir/x")),
            ),
            ("pc:", Some((host(None, "pc", None, false), ""))),
            ("[::1]:/x", Some((host(None, "::1", None, false), "/x"))),
            (
                "me@[fe80::1]:x",
                Some((host(Some("me"), "fe80::1", None, false), "x")),
            ),
            ("pc::mod/x", Some((host(None, "pc", None, true), "mod/x"))),
            (
                "rsync://me@pc:99/mod/",
                Some((host(Some("me"), "pc", Some(99), true), "mod/")),
            ),
            ("rsync://pc", Some((host(None, "pc", None, true), ""))),
            ("-oProxyCommand=x:y", None),
        ] {
            let wanted = wanted.map(|(host, path)| (host, path.as_bytes().to_vec()));
            assert_eq!(parse(text.as_bytes()), wanted, "{text}");
        }
    }

    #[test]
    fn quotes() {
        assert_eq!(quoted(b"a b*$x", true), b"a\\ b*\\$x");
        assert_eq!(quoted(b"--x=*.o", false), b"--x=\\*.o");
        assert_eq!(quoted(b"", false), b"''");
        assert_eq!(
            words("ssh -p 22 -i 'my key'"),
            ["ssh", "-p", "22", "-i", "my key"]
        );
        assert_eq!(
            letters(b"any carnal pleasure"),
            "YW55IGNhcm5hbCBwbGVhc3VyZQ"
        );
    }
}
