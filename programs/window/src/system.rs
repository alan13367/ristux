//! The few calls of the system that `std` does not have.

use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, BorrowedFd},
    slice,
    time::Duration,
};

/// A file that a program waits for, together with its window.
pub struct Watch<'a> {
    pub file: BorrowedFd<'a>,
    /// Waits until it can be written, and otherwise until it can be read.
    pub wants_to_write: bool,
    /// Something can be done with it now, or it is closed at the other end.
    pub is_ready: bool,
}

/// A file in memory that has no name.
#[cfg(target_os = "linux")]
pub fn memory(len: u64) -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: the name ends with a zero, and the number is that of a new file.
    let file = unsafe {
        let fd = libc::memfd_create(c"window".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_fd(fd)
    };
    file.set_len(len)?;
    Ok(file)
}

/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
pub fn memory(_: u64) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

pub fn bytes(pixels: &[u32]) -> &[u8] {
    // SAFETY: numbers consist of bytes without any gaps.
    unsafe { slice::from_raw_parts(pixels.as_ptr().cast(), size_of_val(pixels)) }
}

/// Reading and writing return at once, also when nothing can be done.
pub fn never_wait(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: only the flags of the file change.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub struct Ready {
    pub connection: bool,
    pub transfers: Vec<bool>,
}

/// Waits for the connection, for the files of the program, and for texts on their way from or to
/// other programs. Returns nothing if a signal came first.
pub fn wait(
    connection: BorrowedFd,
    files: &mut [Watch],
    transfers: &[(BorrowedFd, bool)],
    timeout: Option<Duration>,
) -> io::Result<Option<Ready>> {
    let poll = |file: BorrowedFd, wants_to_write: bool| libc::pollfd {
        fd: file.as_raw_fd(),
        events: if wants_to_write {
            libc::POLLOUT
        } else {
            libc::POLLIN
        },
        revents: 0,
    };
    let mut polls = vec![poll(connection, false)];
    polls.extend(files.iter().map(|it| poll(it.file, it.wants_to_write)));
    polls.extend(transfers.iter().map(|(file, writes)| poll(*file, *writes)));
    let millis = timeout.map_or(-1, |timeout| {
        // Rounded up, because it would only have to wait again.
        let millis = timeout.as_micros().div_ceil(1000);
        i32::try_from(millis).unwrap_or(i32::MAX)
    });
    // SAFETY: the list has this length.
    let result = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as _, millis) };
    if result < 0 {
        let error = io::Error::last_os_error();
        files.iter_mut().for_each(|file| file.is_ready = false);
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(None),
            _ => Err(error),
        };
    }
    let mut ready = polls.iter().map(|poll| poll.revents != 0);
    let connection = ready.next().unwrap_or(false);
    for file in files {
        file.is_ready = ready.next().unwrap_or(false);
    }
    Ok(Some(Ready {
        connection,
        transfers: ready.collect(),
    }))
}
