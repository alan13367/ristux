//! `sftp-server` gives the files of this computer to `scp` and `sftp` at the other side. It runs
//! with the rights of whoever logged in, and speaks over its input and output.

use std::{
    collections::HashMap,
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions, ReadDir},
    io::{self, BufReader, BufWriter, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime},
};

use ristux_programs::{accounts::Account, describe};
use ristux_ssh::{
    sftp::{Attributes, LONGEST_MESSAGE, flags, kind, receive, send, status},
    wire::{self, Put, Reader},
};

const MOST_HANDLES: usize = 128;
const MOST_DATA: u32 = LONGEST_MESSAGE as u32 - 1024;
/// Entries of a directory in one answer.
const PORTION: usize = 100;

const EXTENSIONS: [(&str, &str); 5] = [
    ("posix-rename@openssh.com", "1"),
    ("hardlink@openssh.com", "1"),
    ("fsync@openssh.com", "1"),
    ("limits@openssh.com", "1"),
    ("expand-path@openssh.com", "1"),
];

enum Handle {
    File { file: File, appends: bool },
    Directory { path: PathBuf, entries: ReadDir },
}

#[derive(Default)]
struct Server {
    handles: HashMap<u32, Handle>,
    next: u32,
    names: HashMap<u32, String>,
}

enum Failure {
    Io(io::Error),
    Status(u32, &'static str),
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<wire::Error> for Failure {
    fn from(_: wire::Error) -> Self {
        Self::Status(status::BAD_MESSAGE, "Bad message")
    }
}

type Answer = Result<(u8, Vec<u8>), Failure>;

const NO_HANDLE: Failure = Failure::Status(status::FAILURE, "there is no such handle");

fn path<'a>(reader: &mut Reader<'a>) -> wire::Result<&'a Path> {
    let bytes = reader.bytes()?;
    Ok(Path::new(OsStr::from_bytes(if bytes.is_empty() {
        b"."
    } else {
        bytes
    })))
}

fn done(result: io::Result<()>) -> Answer {
    result?;
    Err(Failure::Status(status::OK, "Success"))
}

fn attributes(info: &Metadata) -> Answer {
    let mut data = Vec::new();
    Attributes::of(info).put(&mut data);
    Ok((kind::ATTRS, data))
}

fn one_name(path: &Path) -> Answer {
    let mut data = Vec::new();
    data.put_u32(1);
    data.put_bytes(path.as_os_str().as_bytes());
    data.put_bytes(path.as_os_str().as_bytes());
    Attributes::default().put(&mut data);
    Ok((kind::NAME, data))
}

/// A path without `.`, `..`, and links. The last part may be missing.
fn real_path(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(err);
            };
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            Ok(fs::canonicalize(parent)?.join(name))
        }
        result => result,
    }
}

/// What can be changed about a file: by its path, or when it is open.
fn change(own: &Attributes, path: Option<&Path>, file: Option<&File>) -> io::Result<()> {
    let open;
    let writable = |path: &Path| OpenOptions::new().write(true).open(path);
    if let Some(size) = own.size {
        match (file, path) {
            (Some(file), _) => file.set_len(size)?,
            (None, Some(path)) => writable(path)?.set_len(size)?,
            _ => {}
        }
    }
    if let Some((user, group)) = own.owner {
        match (file, path) {
            (Some(file), _) => std::os::unix::fs::fchown(file, Some(user), Some(group))?,
            (None, Some(path)) => std::os::unix::fs::chown(path, Some(user), Some(group))?,
            _ => {}
        }
    }
    if let Some(mode) = own.mode {
        let mode = Permissions::from_mode(mode & 0o7777);
        match (file, path) {
            (Some(file), _) => file.set_permissions(mode)?,
            (None, Some(path)) => fs::set_permissions(path, mode)?,
            _ => {}
        }
    }
    if let Some((read, changed)) = own.times {
        let time = |seconds: u32| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.into());
        let times = fs::FileTimes::new()
            .set_accessed(time(read))
            .set_modified(time(changed));
        let file = match (file, path) {
            (Some(file), _) => file,
            (None, Some(path)) => {
                open = File::open(path)?;
                &open
            }
            _ => return Ok(()),
        };
        file.set_times(times)?;
    }
    Ok(())
}

impl Server {
    fn add(&mut self, handle: Handle) -> Answer {
        if self.handles.len() >= MOST_HANDLES {
            return Err(Failure::Status(status::FAILURE, "too many open files"));
        }
        self.next = self.next.wrapping_add(1);
        self.handles.insert(self.next, handle);
        let mut data = Vec::new();
        data.put_bytes(&self.next.to_be_bytes());
        Ok((kind::HANDLE, data))
    }

    fn number(reader: &mut Reader) -> Result<u32, Failure> {
        let bytes = reader.bytes()?;
        Ok(u32::from_be_bytes(bytes.try_into().map_err(|_| NO_HANDLE)?))
    }

    fn handle(&mut self, reader: &mut Reader) -> Result<&mut Handle, Failure> {
        let number = Self::number(reader)?;
        self.handles.get_mut(&number).ok_or(NO_HANDLE)
    }

    fn file(&mut self, reader: &mut Reader) -> Result<(&File, bool), Failure> {
        match self.handle(reader)? {
            Handle::File { file, appends } => Ok((file, *appends)),
            Handle::Directory { .. } => Err(NO_HANDLE),
        }
    }

    fn name_of(&mut self, user: u32) -> &str {
        let find = || Account::by_id(user).map_or_else(|| user.to_string(), |account| account.name);
        self.names.entry(user).or_insert_with(find)
    }

    /// The line of `ls -l`, which `sftp` shows.
    fn line(&mut self, name: &str, info: &Metadata) -> String {
        const LETTERS: [char; 9] = ['r', 'w', 'x', 'r', 'w', 'x', 'r', 'w', 'x'];
        let kind = match info.mode() & libc::S_IFMT as u32 {
            kind if kind == libc::S_IFDIR as u32 => 'd',
            kind if kind == libc::S_IFLNK as u32 => 'l',
            kind if kind == libc::S_IFREG as u32 => '-',
            kind if kind == libc::S_IFCHR as u32 => 'c',
            kind if kind == libc::S_IFBLK as u32 => 'b',
            kind if kind == libc::S_IFSOCK as u32 => 's',
            _ => 'p',
        };
        let mut mode = kind.to_string();
        for (at, letter) in LETTERS.iter().enumerate() {
            mode.push(if info.mode() >> (8 - at) & 1 != 0 {
                *letter
            } else {
                '-'
            });
        }
        let time = ristux_ssh::transfer::short_time(info.mtime());
        let (owner, group) = (self.name_of(info.uid()).to_owned(), info.gid());
        format!(
            "{mode} {:>4} {owner:<8} {group:<8} {:>8} {time} {name}",
            info.nlink(),
            info.size()
        )
    }

    fn list(&mut self, reader: &mut Reader) -> Answer {
        let Handle::Directory { path, entries } = self.handle(reader)? else {
            return Err(NO_HANDLE);
        };
        let path = path.clone();
        let some: Vec<_> = entries.take(PORTION).flatten().collect();
        if some.is_empty() {
            return Err(Failure::Status(status::EOF, "End of file"));
        }
        let mut data = Vec::new();
        let mut count = 0;
        for entry in some {
            // It can be gone by now.
            let Ok(info) = fs::symlink_metadata(path.join(entry.file_name())) else {
                continue;
            };
            let name = entry.file_name();
            data.put_bytes(name.as_bytes());
            data.put_text(&self.line(&name.to_string_lossy(), &info));
            Attributes::of(&info).put(&mut data);
            count += 1;
        }
        let mut all = Vec::new();
        all.put_u32(count);
        all.extend(data);
        Ok((kind::NAME, all))
    }

    fn open(&mut self, reader: &mut Reader) -> Answer {
        let path = path(reader)?;
        let wanted = reader.u32()?;
        let attributes = Attributes::read(reader)?;
        let has = |flag: u32| wanted & flag != 0;
        let mut options = OpenOptions::new();
        options
            .read(has(flags::READ))
            .write(has(flags::WRITE))
            .append(has(flags::APPEND))
            .mode(attributes.mode.unwrap_or(0o666) & 0o7777)
            .custom_flags(libc::O_NOCTTY);
        if has(flags::WRITE) {
            options.truncate(has(flags::TRUNCATE) && !has(flags::APPEND));
            options.create(has(flags::CREATE));
            options.create_new(has(flags::CREATE) && has(flags::EXCLUSIVE));
        }
        let file = options.open(path)?;
        let appends = has(flags::APPEND);
        self.add(Handle::File { file, appends })
    }

    fn answer(&mut self, kind: u8, mut reader: Reader) -> Answer {
        let reader = &mut reader;
        match kind {
            kind::OPEN => self.open(reader),
            kind::CLOSE => {
                let number = Self::number(reader)?;
                self.handles.remove(&number).ok_or(NO_HANDLE)?;
                done(Ok(()))
            }
            kind::READ => {
                let (file, _) = self.file(reader)?;
                let (at, len) = (reader.u64()?, reader.u32()?.min(MOST_DATA));
                let mut buffer = vec![0; len as usize];
                let count = file.read_at(&mut buffer, at)?;
                if count == 0 && len > 0 {
                    return Err(Failure::Status(status::EOF, "End of file"));
                }
                let mut data = Vec::with_capacity(count + 4);
                data.put_bytes(&buffer[..count]);
                Ok((kind::DATA, data))
            }
            kind::WRITE => {
                let (mut file, appends) = self.file(reader)?;
                let (at, bytes) = (reader.u64()?, reader.bytes()?);
                done(if appends {
                    file.write_all(bytes)
                } else {
                    file.write_all_at(bytes, at)
                })
            }
            kind::STAT => attributes(&fs::metadata(path(reader)?)?),
            kind::LSTAT => attributes(&fs::symlink_metadata(path(reader)?)?),
            kind::FSTAT => attributes(&self.file(reader)?.0.metadata()?),
            kind::SETSTAT => {
                let path = path(reader)?;
                done(change(&Attributes::read(reader)?, Some(path), None))
            }
            kind::FSETSTAT => {
                let (file, _) = self.file(reader)?;
                done(change(&Attributes::read(reader)?, None, Some(file)))
            }
            kind::OPENDIR => {
                let path = path(reader)?.to_owned();
                let entries = fs::read_dir(&path)?;
                self.add(Handle::Directory { path, entries })
            }
            kind::READDIR => self.list(reader),
            kind::REMOVE => done(fs::remove_file(path(reader)?)),
            kind::MKDIR => {
                let path = path(reader)?;
                let mode = Attributes::read(reader)?.mode.unwrap_or(0o777);
                done(DirBuilder::new().mode(mode & 0o7777).create(path))
            }
            kind::RMDIR => done(fs::remove_dir(path(reader)?)),
            kind::REALPATH => one_name(&real_path(path(reader)?)?),
            kind::RENAME => {
                let (from, to) = (path(reader)?, path(reader)?);
                // This one must not replace anything.
                if fs::symlink_metadata(to).is_ok() {
                    return Err(Failure::Status(status::FAILURE, "File exists"));
                }
                done(fs::rename(from, to))
            }
            kind::READLINK => one_name(&fs::read_link(path(reader)?)?),
            kind::SYMLINK => {
                let (target, link) = (path(reader)?, path(reader)?);
                done(std::os::unix::fs::symlink(target, link))
            }
            kind::EXTENDED => match reader.text()? {
                "posix-rename@openssh.com" => done(fs::rename(path(reader)?, path(reader)?)),
                "hardlink@openssh.com" => done(fs::hard_link(path(reader)?, path(reader)?)),
                "fsync@openssh.com" => done(self.file(reader)?.0.sync_all()),
                "limits@openssh.com" => {
                    let mut data = Vec::new();
                    for limit in [
                        LONGEST_MESSAGE as u64,
                        MOST_DATA.into(),
                        MOST_DATA.into(),
                        MOST_HANDLES as u64,
                    ] {
                        data.put_u64(limit);
                    }
                    Ok((201, data))
                }
                "expand-path@openssh.com" => {
                    let path = path(reader)?;
                    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
                    match path.strip_prefix("~") {
                        Ok(rest) => one_name(&home.join(rest)),
                        Err(_) => one_name(&real_path(path)?),
                    }
                }
                _ => Err(Failure::Status(
                    status::UNSUPPORTED,
                    "Operation unsupported",
                )),
            },
            _ => Err(Failure::Status(
                status::UNSUPPORTED,
                "Operation unsupported",
            )),
        }
    }
}

fn run() -> io::Result<()> {
    let mut input = BufReader::with_capacity(LONGEST_MESSAGE, io::stdin().lock());
    let mut output = BufWriter::with_capacity(LONGEST_MESSAGE, io::stdout().lock());
    let mut server = Server::default();
    loop {
        // Answers wait only as long as there are more questions already.
        if input.buffer().is_empty() {
            output.flush()?;
        }
        let (kind, data) = match receive(&mut input) {
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return output.flush(),
            result => result?,
        };
        if kind == kind::INIT {
            let mut answer = Vec::new();
            answer.put_u32(3);
            for (name, version) in EXTENSIONS {
                answer.put_text(name);
                answer.put_text(version);
            }
            send(&mut output, kind::VERSION, &answer)?;
            continue;
        }
        let mut reader = Reader(&data);
        let id = reader.u32().map_err(|_| io::ErrorKind::InvalidData)?;
        let (kind, data) = server.answer(kind, reader).unwrap_or_else(|failure| {
            let (code, why) = match failure {
                Failure::Status(code, why) => (code, why.to_owned()),
                Failure::Io(err) => match err.kind() {
                    io::ErrorKind::NotFound => (status::NO_SUCH_FILE, "No such file".to_owned()),
                    io::ErrorKind::PermissionDenied => {
                        (status::PERMISSION_DENIED, "Permission denied".to_owned())
                    }
                    _ => (status::FAILURE, describe(&err)),
                },
            };
            let mut data = Vec::new();
            data.put_u32(code);
            data.put_text(&why);
            data.put_text("");
            (kind::STATUS, data)
        });
        send(&mut output, kind, &[&id.to_be_bytes(), &data[..]].concat())?;
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("sftp-server: {}", describe(&err));
            ExitCode::FAILURE
        }
    }
}
