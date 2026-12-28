//! What the service for sticks and memory cards tells programs, and what they can ask it for.
//!
//! A request is a line: `list`, `watch`, `mount NAME`, `unmount NAME`, or `eject NAME`, with the
//! name of a partition or disk. `list` and `watch` give one line for each volume and an empty line
//! after them, and `watch` does that again whenever something changes. The others give `ok` or
//! `error`, and a text after a tab. `describe` gives what `lsblk -P` finds about all disks, for
//! people at the computer.

use std::{
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
};

pub const SOCKET: &str = "/run/volumes";

/// A volume that can be taken away.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Volume {
    /// Such as `sdb1`.
    pub name: String,
    /// The disk that it is on, such as `sdb`.
    pub disk: String,
    /// Such as `vfat`.
    pub kind: String,
    pub bytes: u64,
    /// What people call it.
    pub title: String,
    /// Where its files are, once it is open.
    pub place: Option<PathBuf>,
    /// Why it is not open.
    pub problem: String,
}

fn cleaned(text: &str) -> String {
    let clean = |letter: char| if letter.is_control() { ' ' } else { letter };
    text.chars().map(clean).collect()
}

impl Volume {
    pub fn to_line(&self) -> String {
        let place = self.place.as_deref().map(|place| place.to_string_lossy());
        let fields = [
            &self.name,
            &self.disk,
            &self.kind,
            &self.bytes.to_string(),
            &self.title,
            place.as_deref().unwrap_or_default(),
            &self.problem,
        ];
        fields.map(cleaned).join("\t")
    }

    pub fn from_line(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, disk, kind, bytes, title, place, problem] = fields[..] else {
            return None;
        };
        Some(Self {
            name: name.to_owned(),
            disk: disk.to_owned(),
            kind: kind.to_owned(),
            bytes: bytes.parse().ok()?,
            title: title.to_owned(),
            place: (!place.is_empty()).then(|| place.into()),
            problem: problem.to_owned(),
        })
    }
}

/// Asks for something that takes until it is done. The inner error is what to tell the user.
pub fn ask(what: &str, name: &str) -> io::Result<Result<String, String>> {
    let mut stream = UnixStream::connect(SOCKET)?;
    writeln!(stream, "{what} {name}")?;
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer)?;
    let (state, text) = answer
        .trim_end_matches('\n')
        .split_once('\t')
        .unwrap_or_default();
    match state {
        "ok" => Ok(Ok(text.to_owned())),
        "error" => Ok(Err(text.to_owned())),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

pub fn list() -> io::Result<Vec<Volume>> {
    let mut stream = UnixStream::connect(SOCKET)?;
    stream.write_all(b"list\n")?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    Ok(text.lines().filter_map(Volume::from_line).collect())
}

/// What is known about all disks, also what only root can read: a line for each disk and
/// partition, with pairs such as `KNAME="sda1"`. The sizes are in bytes.
pub fn describe() -> io::Result<String> {
    let mut stream = UnixStream::connect(SOCKET)?;
    stream.write_all(b"describe\n")?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    Ok(text)
}

/// Hears of all changes. While somebody does, new volumes are opened by themselves for the user
/// of that program.
pub struct Watch {
    stream: UnixStream,
    text: Vec<u8>,
}

impl Watch {
    pub fn new() -> io::Result<Self> {
        let mut stream = UnixStream::connect(SOCKET)?;
        stream.write_all(b"watch\n")?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            text: Vec::new(),
        })
    }

    /// Waits until there is news.
    pub fn wait(&mut self) -> io::Result<Vec<Volume>> {
        self.stream.set_nonblocking(false)?;
        let mut bytes = [0; 4096];
        let list = loop {
            if let Some(list) = last_list(&mut self.text) {
                break list;
            }
            match self.stream.read(&mut bytes) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(count) => self.text.extend_from_slice(&bytes[..count]),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        };
        self.stream.set_nonblocking(true)?;
        Ok(list)
    }

    /// The volumes as they are now, or nothing if there is no news. Never waits. After an error,
    /// the service is gone.
    pub fn news(&mut self) -> io::Result<Option<Vec<Volume>>> {
        let mut bytes = [0; 4096];
        loop {
            match self.stream.read(&mut bytes) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(count) => self.text.extend_from_slice(&bytes[..count]),
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(last_list(&mut self.text))
    }
}

impl AsFd for Watch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// Takes the last complete list from what has arrived, and leaves the beginning of the next one.
fn last_list(text: &mut Vec<u8>) -> Option<Vec<Volume>> {
    let is_end = |at: &usize| text[*at] == b'\n' && (*at == 0 || text[*at - 1] == b'\n');
    let ends: Vec<usize> = (0..text.len()).filter(is_end).collect();
    let end = *ends.last()?;
    let start = ends.iter().rev().nth(1).map_or(0, |at| at + 1);
    let list = String::from_utf8_lossy(&text[start..end]).into_owned();
    text.drain(..=end);
    Some(list.lines().filter_map(Volume::from_line).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(name: &str) -> Volume {
        Volume {
            name: name.into(),
            disk: "sdb".into(),
            kind: "vfat".into(),
            bytes: 1 << 30,
            title: "My stick".into(),
            place: Some("/media/alice/My stick".into()),
            problem: String::new(),
        }
    }

    #[test]
    fn lines() {
        let one = volume("sdb1");
        assert_eq!(Volume::from_line(&one.to_line()), Some(one.clone()));
        let strange = Volume {
            title: "a\tb\nc".into(),
            place: None,
            ..one
        };
        let read = Volume::from_line(&strange.to_line()).unwrap();
        assert_eq!((&*read.title, read.place), ("a b c", None));
        assert_eq!(Volume::from_line("sdb1\tsdb"), None);
    }

    #[test]
    fn lists() {
        let [one, two] = ["sdb1", "sdb2"].map(volume);
        let mut text = format!(
            "{}\n\n{}\n{}\n\nsdb",
            one.to_line(),
            one.to_line(),
            two.to_line()
        );
        let mut bytes = std::mem::take(&mut text).into_bytes();
        assert_eq!(last_list(&mut bytes), Some(vec![one, two]));
        assert_eq!(bytes, b"sdb");
        assert_eq!(last_list(&mut bytes), None);
        assert_eq!(last_list(&mut b"\n".to_vec()), Some(vec![]));
        assert_eq!(last_list(&mut Vec::new()), None);
    }
}
