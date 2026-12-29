//! The socket of the desktop, whose requests `programs/desktop/src/control.rs` describes.

use std::{
    env,
    fs::File,
    io::{self, Read, Seek, Write},
    mem,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::UnixStream,
    },
    path::PathBuf,
};

use ristux_drawing::paint::Picture;
use ristux_programs::describe;

use crate::Result;

/// The modifiers of `key`, as the desktop counts them.
const HELD: [(&str, u32); 8] = [
    ("shift", 1),
    ("ctrl", 4),
    ("control", 4),
    ("alt", 8),
    ("super", 64),
    ("win", 64),
    ("cmd", 64),
    ("altgr", 128),
];

/// Names of keys, with the numbers of Linux.
const KEYS: [(&str, u16); 40] = [
    ("escape", 1),
    ("esc", 1),
    ("backspace", 14),
    ("tab", 15),
    ("enter", 28),
    ("return", 28),
    ("space", 57),
    ("home", 102),
    ("up", 103),
    ("pageup", 104),
    ("page_up", 104),
    ("left", 105),
    ("right", 106),
    ("end", 107),
    ("down", 108),
    ("pagedown", 109),
    ("page_down", 109),
    ("insert", 110),
    ("delete", 111),
    ("del", 111),
    ("menu", 127),
    ("super", 125),
    ("print", 99),
    ("f1", 59),
    ("f2", 60),
    ("f3", 61),
    ("f4", 62),
    ("f5", 63),
    ("f6", 64),
    ("f7", 65),
    ("f8", 66),
    ("f9", 67),
    ("f10", 68),
    ("f11", 87),
    ("f12", 88),
    ("plus", 13),
    ("minus", 12),
    ("comma", 51),
    ("period", 52),
    ("slash", 53),
];

/// The letters and digits by their places on the keyboard. Shortcuts go by the place, too.
const ROWS: [(u16, &str); 4] = [
    (2, "1234567890-="),
    (16, "qwertyuiop[]"),
    (30, "asdfghjkl;'"),
    (44, "zxcvbnm,./"),
];

/// The request for something such as `ctrl+shift+t`.
pub fn keys(text: &str) -> Result<String> {
    let lower = text.to_lowercase();
    let mut held = 0;
    let mut names: Vec<&str> = lower.split('+').map(str::trim).collect();
    let last = names.pop().filter(|name| !name.is_empty());
    let last = last.ok_or("which key? such as 'ctrl+s'")?;
    for name in names {
        let modifier = HELD.iter().find(|(known, _)| *known == name);
        held |= modifier.ok_or_else(|| format!("'{name}' cannot be held"))?.1;
    }
    let named = KEYS.iter().find(|(known, _)| *known == last).map(|it| it.1);
    let mut letters = last.chars();
    let letter = letters.next().filter(|_| letters.next().is_none());
    let typed = || {
        ROWS.iter()
            .find_map(|(first, row)| Some(first + row.chars().position(|it| Some(it) == letter)? as u16))
    };
    let code = named.or_else(typed).ok_or_else(|| format!("no such key: '{last}'"))?;
    Ok(format!("key {code} {held}"))
}

pub struct Desk {
    stream: UnixStream,
}

impl Desk {
    pub fn connect() -> Result<Self> {
        let missing = "there is no desktop here; this works in a session of the desktop";
        let directory = env::var_os("XDG_RUNTIME_DIR").ok_or(missing)?;
        let name = env::var_os("WAYLAND_DISPLAY").filter(|name| !name.is_empty());
        let mut name = name.ok_or(missing)?;
        name.push("-control");
        let path = PathBuf::from(directory).join(name);
        let stream = UnixStream::connect(&path)
            .map_err(|error| format!("{}: {}", path.display(), describe(&error)))?;
        Ok(Self { stream })
    }

    /// Waits until the user has answered, if they were not asked before.
    pub fn open(right: &str) -> Result<Self> {
        let mut desk = Self::connect()?;
        desk.ask(&format!("ask {right}"))?;
        Ok(desk)
    }

    pub fn ask(&mut self, request: &str) -> Result<()> {
        self.request(request).map(drop)
    }

    /// The answer to a request, without `ok`, and the file that came with it.
    fn request(&mut self, request: &str) -> Result<(String, Option<File>)> {
        let broken = |error: io::Error| format!("the desktop: {}", describe(&error));
        let line = format!("{request}\n");
        self.stream.write_all(line.as_bytes()).map_err(broken)?;
        let mut answer = Vec::new();
        let mut file = None;
        while !answer.ends_with(b"\n") {
            let mut part = [0; 512];
            let (count, new) = receive(&self.stream, &mut part).map_err(broken)?;
            if count == 0 {
                return Err("the desktop has ended".into());
            }
            answer.extend(&part[..count]);
            file = new.or(file);
        }
        let answer = String::from_utf8_lossy(&answer);
        match answer.trim_end().split_once(' ') {
            Some(("error", error)) => Err(error.into()),
            Some((_, rest)) => Ok((rest.into(), file)),
            None => Ok((String::new(), file)),
        }
    }

    fn contents(&mut self, request: &str) -> Result<(String, Vec<u8>)> {
        let (answer, file) = self.request(request)?;
        let mut file = file.ok_or("the desktop has sent nothing")?;
        let mut bytes = Vec::new();
        file.rewind()
            .and_then(|()| file.read_to_end(&mut bytes))
            .map_err(|error| describe(&error))?;
        Ok((answer, bytes))
    }

    pub fn text(&mut self, request: &str) -> Result<String> {
        let (_, bytes) = self.contents(request)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// What can be seen, in words.
    pub fn words(&mut self) -> Result<String> {
        self.text("describe")
    }

    pub fn picture(&mut self) -> Result<Picture> {
        let (size, bytes) = self.contents("picture")?;
        let (width, height) = size.split_once(' ').ok_or("a picture without a size")?;
        let (width, height) = (crate::number(width)?, crate::number(height)?);
        let pixels = bytes.as_chunks().0.iter().map(|it| u32::from_ne_bytes(*it));
        let pixels: Vec<u32> = pixels.collect();
        if pixels.len() != width as usize * height as usize {
            return Err("the picture is not complete".into());
        }
        Ok(Picture {
            width,
            height,
            pixels: pixels.into(),
            is_opaque: true,
        })
    }

    pub fn type_text(&mut self, text: &str) -> Result<()> {
        let mut text = text;
        // One request is not longer than a line of the desktop may be.
        while !text.is_empty() {
            let end = text.char_indices().nth(1000).map_or(text.len(), |it| it.0);
            let (part, rest) = text.split_at(end);
            let part = part
                .replace('\\', "\\\\")
                .replace('\n', "\\n")
                .replace('\t', "\\t");
            self.ask(&format!("type {part}"))?;
            text = rest;
        }
        Ok(())
    }
}

/// Reads from a socket, and takes an open file that comes along.
fn receive(stream: &UnixStream, bytes: &mut [u8]) -> io::Result<(usize, Option<File>)> {
    let mut control = [0u64; 4];
    let mut part = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    // SAFETY: the structure may consist of zeros, and all it points to lives longer than the call.
    // The kernel says how much control data there is, and an open file that it names is ours.
    unsafe {
        let mut message: libc::msghdr = mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = size_of_val(&control) as _;
        #[cfg(target_os = "macos")]
        let flags = 0;
        #[cfg(not(target_os = "macos"))]
        let flags = libc::MSG_CMSG_CLOEXEC;
        let count = libc::recvmsg(stream.as_raw_fd(), &raw mut message, flags);
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        let has_file = !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS;
        let file = has_file.then(|| {
            let fd = libc::CMSG_DATA(header).cast::<libc::c_int>().read_unaligned();
            File::from_raw_fd(fd)
        });
        Ok((count as usize, file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_names() {
        assert_eq!(keys("ctrl+s").unwrap(), "key 31 4");
        assert_eq!(keys("Ctrl+Shift+T").unwrap(), "key 20 5");
        assert_eq!(keys("alt+F4").unwrap(), "key 62 8");
        assert_eq!(keys("enter").unwrap(), "key 28 0");
        assert_eq!(keys("ctrl+m").unwrap(), "key 50 4");
        for wrong in ["", "ctrl+", "x+s", "ctrl+nothing"] {
            assert!(keys(wrong).is_err(), "{wrong}");
        }
    }
}
