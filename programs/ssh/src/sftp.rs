//! Files of another computer (version 3 of SFTP, as OpenSSH has it): what both sides need, and
//! the side of the client.

use std::{
    collections::{HashMap, VecDeque},
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::unix::fs::{FileExt, MetadataExt},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use ristux_programs::glob;

use crate::wire::{Put, Reader};

/// Numbers of messages.
pub mod kind {
    pub const INIT: u8 = 1;
    pub const VERSION: u8 = 2;
    pub const OPEN: u8 = 3;
    pub const CLOSE: u8 = 4;
    pub const READ: u8 = 5;
    pub const WRITE: u8 = 6;
    pub const LSTAT: u8 = 7;
    pub const FSTAT: u8 = 8;
    pub const SETSTAT: u8 = 9;
    pub const FSETSTAT: u8 = 10;
    pub const OPENDIR: u8 = 11;
    pub const READDIR: u8 = 12;
    pub const REMOVE: u8 = 13;
    pub const MKDIR: u8 = 14;
    pub const RMDIR: u8 = 15;
    pub const REALPATH: u8 = 16;
    pub const STAT: u8 = 17;
    pub const RENAME: u8 = 18;
    pub const READLINK: u8 = 19;
    pub const SYMLINK: u8 = 20;
    pub const EXTENDED: u8 = 200;
    pub const STATUS: u8 = 101;
    pub const HANDLE: u8 = 102;
    pub const DATA: u8 = 103;
    pub const NAME: u8 = 104;
    pub const ATTRS: u8 = 105;
}

/// How something went.
pub mod status {
    pub const OK: u32 = 0;
    pub const EOF: u32 = 1;
    pub const NO_SUCH_FILE: u32 = 2;
    pub const PERMISSION_DENIED: u32 = 3;
    pub const FAILURE: u32 = 4;
    pub const BAD_MESSAGE: u32 = 5;
    pub const UNSUPPORTED: u32 = 8;
}

/// How a file is opened.
pub mod flags {
    pub const READ: u32 = 1;
    pub const WRITE: u32 = 2;
    pub const APPEND: u32 = 4;
    pub const CREATE: u32 = 8;
    pub const TRUNCATE: u32 = 16;
    pub const EXCLUSIVE: u32 = 32;
}

pub const LONGEST_MESSAGE: usize = 256 << 10;
/// What is read or written with one message. All servers take this much.
const PORTION: u32 = 32 << 10;
/// Messages on their way at the same time, so that long ways do not make it slow.
const MOST_WAITING: usize = 64;

/// What is known about a file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Attributes {
    pub size: Option<u64>,
    pub owner: Option<(u32, u32)>,
    pub mode: Option<u32>,
    /// When it was read and changed last.
    pub times: Option<(u32, u32)>,
}

impl Attributes {
    pub fn of(info: &Metadata) -> Self {
        let time = |time: i64| time.clamp(0, u32::MAX.into()) as u32;
        Self {
            size: Some(info.size()),
            owner: Some((info.uid(), info.gid())),
            mode: Some(info.mode()),
            times: Some((time(info.atime()), time(info.mtime()))),
        }
    }

    pub fn put(&self, data: &mut Vec<u8>) {
        let known = [
            self.size.is_some(),
            self.owner.is_some(),
            self.mode.is_some(),
            self.times.is_some(),
        ];
        let flags = known
            .iter()
            .enumerate()
            .map(|(at, is_known)| u32::from(*is_known) << at)
            .sum();
        data.put_u32(flags);
        if let Some(size) = self.size {
            data.put_u64(size);
        }
        for (first, second) in self.owner.iter().chain(&None) {
            data.put_u32(*first);
            data.put_u32(*second);
        }
        if let Some(mode) = self.mode {
            data.put_u32(mode);
        }
        if let Some((read, changed)) = self.times {
            data.put_u32(read);
            data.put_u32(changed);
        }
    }

    pub fn read(reader: &mut Reader) -> crate::wire::Result<Self> {
        let flags = reader.u32()?;
        let mut found = Self::default();
        if flags & 1 != 0 {
            found.size = Some(reader.u64()?);
        }
        if flags & 2 != 0 {
            found.owner = Some((reader.u32()?, reader.u32()?));
        }
        if flags & 4 != 0 {
            found.mode = Some(reader.u32()?);
        }
        if flags & 8 != 0 {
            found.times = Some((reader.u32()?, reader.u32()?));
        }
        if flags & 0x8000_0000 != 0 {
            for _ in 0..reader.u32()? {
                (reader.bytes()?, reader.bytes()?);
            }
        }
        Ok(found)
    }

    fn is(&self, kind: u32) -> bool {
        self.mode
            .is_some_and(|mode| mode & libc::S_IFMT as u32 == kind)
    }

    pub fn is_directory(&self) -> bool {
        self.is(libc::S_IFDIR as u32)
    }

    pub fn is_link(&self) -> bool {
        self.is(libc::S_IFLNK as u32)
    }

    pub fn is_file(&self) -> bool {
        self.is(libc::S_IFREG as u32)
    }
}

/// Reads one message: its kind, and the rest.
pub fn receive(input: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    input.read_exact(&mut head)?;
    let [a, b, c, d, kind] = head;
    let len = u32::from_be_bytes([a, b, c, d]) as usize;
    if len == 0 || len > LONGEST_MESSAGE {
        // This is what one gets when a shell writes something at its start.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Received message too long",
        ));
    }
    let mut data = vec![0; len - 1];
    input.read_exact(&mut data)?;
    Ok((kind, data))
}

pub fn send(output: &mut impl Write, kind: u8, data: &[u8]) -> io::Result<()> {
    let mut message = Vec::with_capacity(data.len() + 5);
    message.put_u32(data.len() as u32 + 1);
    message.push(kind);
    message.extend(data);
    output.write_all(&message)
}

/// A file at the other side.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// The line that `ls -l` would show.
    pub line: String,
    pub attributes: Attributes,
}

pub struct Client {
    program: Child,
    input: ChildStdout,
    output: ChildStdin,
    next: u32,
    has_better_rename: bool,
}

pub struct Handle(Vec<u8>);

fn broken<T>(_: T) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the server does not follow the protocol",
    )
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The error that a status stands for.
fn error_of(data: &[u8]) -> io::Error {
    let mut reader = Reader(data);
    let code = reader.u32().unwrap_or(status::FAILURE);
    let why = reader
        .text()
        .unwrap_or_default()
        .replace(char::is_control, " ");
    match code {
        status::EOF => io::ErrorKind::UnexpectedEof.into(),
        status::NO_SUCH_FILE => io::Error::from_raw_os_error(libc::ENOENT),
        status::PERMISSION_DENIED => io::Error::from_raw_os_error(libc::EACCES),
        _ if why.is_empty() => io::Error::other("Failure"),
        _ => io::Error::other(why),
    }
}

impl Client {
    /// Starts `ssh`, which starts the server at the other side.
    pub fn start(mut ssh: Command) -> io::Result<Self> {
        let mut program = ssh.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let (Some(output), Some(input)) = (program.stdin.take(), program.stdout.take()) else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        let mut client = Self {
            program,
            input,
            output,
            next: 0,
            has_better_rename: false,
        };
        send(&mut client.output, kind::INIT, &3u32.to_be_bytes())?;
        let (kind, data) = receive(&mut client.input)?;
        let mut reader = Reader(&data);
        if kind != kind::VERSION || reader.u32().map_err(broken)? < 3 {
            return Err(broken(()));
        }
        while let (Ok(name), Ok(_)) = (reader.bytes(), reader.bytes()) {
            client.has_better_rename |= name == b"posix-rename@openssh.com";
        }
        Ok(client)
    }

    /// Ends the connection, and gives the status of `ssh`.
    pub fn end(self) -> u8 {
        let Self {
            mut program,
            input,
            output,
            ..
        } = self;
        drop((input, output));
        program
            .wait()
            .ok()
            .and_then(|status| status.code())
            .unwrap_or(255) as u8
    }

    fn ask(&mut self, kind: u8, data: &[u8]) -> io::Result<u32> {
        let id = self.next;
        self.next = self.next.wrapping_add(1);
        send(&mut self.output, kind, &[&id.to_be_bytes(), data].concat())?;
        Ok(id)
    }

    fn answer(&mut self) -> io::Result<(u32, u8, Vec<u8>)> {
        let (kind, mut data) = receive(&mut self.input)?;
        let id = Reader(&data).u32().map_err(broken)?;
        data.drain(..4);
        Ok((id, kind, data))
    }

    /// Asks, and waits for an answer of one kind.
    fn call(&mut self, kind: u8, data: &[u8], wanted: u8) -> io::Result<Vec<u8>> {
        let id = self.ask(kind, data)?;
        let (own, kind, data) = self.answer()?;
        match kind {
            _ if own != id => Err(broken(())),
            _ if kind == wanted && kind != kind::STATUS => Ok(data),
            kind::STATUS
                if wanted == kind::STATUS && Reader(&data).u32().is_ok_and(|code| code == 0) =>
            {
                Ok(data)
            }
            kind::STATUS => Err(error_of(&data)),
            _ => Err(broken(())),
        }
    }

    fn call_with(&mut self, kind: u8, paths: &[&str], wanted: u8) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        paths.iter().for_each(|path| data.put_text(path));
        self.call(kind, &data, wanted)
    }

    pub fn stat(&mut self, path: &str, follows: bool) -> io::Result<Attributes> {
        let kind = if follows { kind::STAT } else { kind::LSTAT };
        let data = self.call_with(kind, &[path], kind::ATTRS)?;
        Attributes::read(&mut Reader(&data)).map_err(broken)
    }

    pub fn change(&mut self, path: &str, attributes: &Attributes) -> io::Result<()> {
        let mut data = Vec::new();
        data.put_text(path);
        attributes.put(&mut data);
        self.call(kind::SETSTAT, &data, kind::STATUS).map(drop)
    }

    pub fn real_path(&mut self, path: &str) -> io::Result<String> {
        self.name(kind::REALPATH, path)
    }

    pub fn read_link(&mut self, path: &str) -> io::Result<String> {
        self.name(kind::READLINK, path)
    }

    fn name(&mut self, kind: u8, path: &str) -> io::Result<String> {
        let data = self.call_with(kind, &[path], kind::NAME)?;
        let mut reader = Reader(&data);
        let count = reader.u32().map_err(broken)?;
        let name = reader.bytes().map_err(broken)?;
        if count == 1 {
            Ok(text(name))
        } else {
            Err(broken(()))
        }
    }

    pub fn make_directory(&mut self, path: &str, mode: u32) -> io::Result<()> {
        let mut data = Vec::new();
        data.put_text(path);
        let mode = Some(mode);
        Attributes {
            mode,
            ..Attributes::default()
        }
        .put(&mut data);
        self.call(kind::MKDIR, &data, kind::STATUS).map(drop)
    }

    pub fn remove_directory(&mut self, path: &str) -> io::Result<()> {
        self.call_with(kind::RMDIR, &[path], kind::STATUS).map(drop)
    }

    pub fn remove(&mut self, path: &str) -> io::Result<()> {
        self.call_with(kind::REMOVE, &[path], kind::STATUS)
            .map(drop)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        if self.has_better_rename {
            return self
                .call_with(
                    kind::EXTENDED,
                    &["posix-rename@openssh.com", from, to],
                    kind::STATUS,
                )
                .map(drop);
        }
        self.call_with(kind::RENAME, &[from, to], kind::STATUS)
            .map(drop)
    }

    /// Makes a symbolic link at `path` that leads to `target`.
    pub fn link(&mut self, target: &str, path: &str) -> io::Result<()> {
        // The other way around than the standard says, as with OpenSSH.
        self.call_with(kind::SYMLINK, &[target, path], kind::STATUS)
            .map(drop)
    }

    /// Everything in a directory, without `.` and `..`, in order.
    pub fn list(&mut self, path: &str) -> io::Result<Vec<Entry>> {
        let handle = self.call_with(kind::OPENDIR, &[path], kind::HANDLE)?;
        let mut entries = Vec::new();
        loop {
            let data = match self.call(kind::READDIR, &handle, kind::NAME) {
                Ok(data) => data,
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(err) => return Err(err),
            };
            let mut reader = Reader(&data);
            for _ in 0..reader.u32().map_err(broken)? {
                let name = text(reader.bytes().map_err(broken)?);
                let line = text(reader.bytes().map_err(broken)?);
                let attributes = Attributes::read(&mut reader).map_err(broken)?;
                // A bad server could send `../../.bashrc`, for example.
                if name != "." && name != ".." && !name.contains('/') && !name.is_empty() {
                    entries.push(Entry {
                        name,
                        line,
                        attributes,
                    });
                }
            }
        }
        self.call(kind::CLOSE, &handle, kind::STATUS)?;
        entries.sort_by(|one, other| one.name.cmp(&other.name));
        Ok(entries)
    }

    pub fn open(&mut self, path: &str, flags: u32, mode: Option<u32>) -> io::Result<Handle> {
        let mut data = Vec::new();
        data.put_text(path);
        data.put_u32(flags);
        Attributes {
            mode,
            ..Attributes::default()
        }
        .put(&mut data);
        self.call(kind::OPEN, &data, kind::HANDLE).map(Handle)
    }

    pub fn close(&mut self, handle: Handle) -> io::Result<()> {
        self.call(kind::CLOSE, &handle.0, kind::STATUS).map(drop)
    }

    /// Copies a file from there. `size` is what it had before, and can be wrong.
    pub fn read_into(
        &mut self,
        handle: &Handle,
        file: &File,
        size: u64,
        mut tell: impl FnMut(u64),
    ) -> io::Result<u64> {
        let mut waiting: HashMap<u32, (u64, u32)> = HashMap::new();
        let mut missing: VecDeque<(u64, u32)> = VecDeque::new();
        let (mut next, mut done, mut has_ended) = (0u64, 0u64, false);
        let mut failed = None;
        loop {
            // Slowly at first, because most files are small.
            let most = if done == 0 { 2 } else { MOST_WAITING };
            while waiting.len() < most && failed.is_none() {
                let (at, len) = match missing.pop_front() {
                    Some(part) => part,
                    // One after the end, to see that it is one
                    None if !has_ended && (next <= size || waiting.is_empty()) => {
                        next += u64::from(PORTION);
                        (next - u64::from(PORTION), PORTION)
                    }
                    None => break,
                };
                let mut data = handle.0.clone();
                data.put_u64(at);
                data.put_u32(len);
                waiting.insert(self.ask(kind::READ, &data)?, (at, len));
            }
            if waiting.is_empty() {
                break;
            }
            let (id, kind, data) = self.answer()?;
            let (at, len) = waiting.remove(&id).ok_or_else(|| broken(()))?;
            match kind {
                kind::DATA => {
                    let bytes = Reader(&data).bytes().map_err(broken)?;
                    if bytes.len() > len as usize || bytes.is_empty() {
                        return Err(broken(()));
                    }
                    if let Err(err) = file.write_all_at(bytes, at) {
                        failed.get_or_insert(err);
                    }
                    let count = bytes.len() as u32;
                    if count < len {
                        missing.push_back((at + u64::from(count), len - count));
                    }
                    done += u64::from(count);
                    tell(done);
                }
                _ => match error_of(&data) {
                    err if err.kind() == io::ErrorKind::UnexpectedEof => has_ended = true,
                    err => drop(failed.get_or_insert(err)),
                },
            }
        }
        failed.map_or(Ok(done), Err)
    }

    /// Copies a file to there.
    pub fn write_from(
        &mut self,
        handle: &Handle,
        mut file: impl Read,
        mut tell: impl FnMut(u64),
    ) -> io::Result<u64> {
        let mut waiting = 0;
        let mut buffer = vec![0; PORTION as usize];
        let (mut at, mut has_ended) = (0u64, false);
        let mut failed = None;
        loop {
            while waiting < MOST_WAITING && !has_ended && failed.is_none() {
                let count = match file.read(&mut buffer) {
                    Ok(count) => count,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        failed = Some(err);
                        break;
                    }
                };
                if count == 0 {
                    has_ended = true;
                    break;
                }
                let mut data = handle.0.clone();
                data.put_u64(at);
                data.put_bytes(&buffer[..count]);
                self.ask(kind::WRITE, &data)?;
                at += count as u64;
                waiting += 1;
                tell(at);
                // Both could wait for ever if nobody read the answers.
                if waiting >= MOST_WAITING / 2 {
                    break;
                }
            }
            if waiting == 0 {
                break;
            }
            let (_, kind, data) = self.answer()?;
            waiting -= 1;
            if kind != kind::STATUS || Reader(&data).u32().map_err(broken)? != status::OK {
                failed.get_or_insert(error_of(&data));
            }
        }
        failed.map_or(Ok(at), Err)
    }

    /// Files that a pattern stands for, or the path itself if it has none.
    pub fn find(&mut self, pattern: &str) -> io::Result<Vec<String>> {
        if !is_pattern(pattern) {
            return Ok(vec![pattern.to_owned()]);
        }
        let start = if pattern.starts_with('/') { "/" } else { "" };
        let mut found = vec![start.to_owned()];
        for part in pattern.split('/').filter(|part| !part.is_empty()) {
            let mut next = Vec::new();
            for directory in found {
                let path = |name: &str| join(&directory, name);
                if !is_pattern(part) {
                    if self.stat(&path(part), false).is_ok() {
                        next.push(path(part));
                    }
                    continue;
                }
                let place = if directory.is_empty() {
                    "."
                } else {
                    &directory
                };
                let entries = self.list(place).unwrap_or_default();
                let fits = entries.iter().filter(|entry| {
                    (part.starts_with('.') || !entry.name.starts_with('.'))
                        && glob::matches(
                            part.as_bytes(),
                            entry.name.as_bytes(),
                            glob::Options::default(),
                        )
                });
                next.extend(fits.map(|entry| path(&entry.name)));
            }
            found = next;
        }
        match found.is_empty() {
            true => Err(io::Error::from_raw_os_error(libc::ENOENT)),
            false => Ok(found),
        }
    }
}

fn is_pattern(text: &str) -> bool {
    glob::is_pattern(text.as_bytes(), false)
}

pub fn join(directory: &str, name: &str) -> String {
    match directory {
        "" => name.to_owned(),
        _ if name.starts_with('/') => name.to_owned(),
        _ if directory.ends_with('/') => format!("{directory}{name}"),
        _ => format!("{directory}/{name}"),
    }
}

/// The last part of a path, for the copy.
pub fn last_part(path: &str) -> &str {
    let path = path.trim_end_matches('/');
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_can_be_read_again() {
        let all = Attributes {
            size: Some(1 << 40),
            owner: Some((1, 2)),
            mode: Some(0o100644),
            times: Some((3, 4)),
        };
        for own in [
            all.clone(),
            Attributes::default(),
            Attributes {
                size: None,
                ..all.clone()
            },
        ] {
            let mut data = Vec::new();
            own.put(&mut data);
            let mut reader = Reader(&data);
            assert_eq!(Attributes::read(&mut reader).unwrap(), own);
            assert!(reader.is_empty());
        }
        assert!(all.is_file() && !all.is_directory() && !all.is_link());
    }

    #[test]
    fn paths() {
        assert_eq!(
            (join("", "a"), join("a", "b"), join("/", "b")),
            ("a".into(), "a/b".into(), "/b".into())
        );
        assert_eq!(join("a", "/b"), "/b");
        assert_eq!(
            (last_part("a/b/"), last_part("b"), last_part("/")),
            ("b", "b", "")
        );
    }
}
