//! The few calls of the system that `std` does not have.

use std::{
    ffi::CStr,
    io, mem,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    ptr, slice,
};

#[cfg(target_os = "linux")]
const CLOSE_ON_EXEC: libc::c_int = libc::MSG_CMSG_CLOEXEC;
/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
const CLOSE_ON_EXEC: libc::c_int = 0;

/// Repeats a call that a signal interrupted.
fn checked(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        if let Ok(result) = usize::try_from(call()) {
            return Ok(result);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// A request whose structure consists of numbers of 4 bytes.
pub fn ask(file: &impl AsRawFd, request: u32, words: &mut [u32]) -> io::Result<()> {
    // The size is a part of the request, so the kernel cannot write more than there is.
    assert!((request >> 16 & 0x3fff) as usize <= size_of_val(words));
    let fd = file.as_raw_fd();
    // SAFETY: the structure is as long as the kernel expects it to be.
    checked(|| unsafe { libc::ioctl(fd, request as _, words.as_mut_ptr()) as isize }).map(|_| ())
}

/// The halves of an address, for `ask`.
pub fn halves<T: ?Sized>(value: *const T) -> [u32; 2] {
    let address = value.cast::<()>() as u64;
    [address as u32, (address >> 32) as u32]
}

/// Memory that is shared with a device, until `unmap` or the end of the program.
pub fn map(file: &impl AsRawFd, offset: u64, len: usize) -> io::Result<&'static mut [u32]> {
    let protection = libc::PROT_READ | libc::PROT_WRITE;
    let fd = file.as_raw_fd();
    // SAFETY: this makes a new mapping, and nobody else knows its address.
    unsafe {
        let address = libc::mmap(
            ptr::null_mut(),
            len,
            protection,
            libc::MAP_SHARED,
            fd,
            offset as _,
        );
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(slice::from_raw_parts_mut(address.cast(), len / 4))
    }
}

/// Gives back what `map` has given.
pub fn unmap(memory: &'static mut [u32]) {
    let len = size_of_val(memory);
    // SAFETY: it is a whole mapping of `map`, and the only reference to it ends here.
    unsafe { libc::munmap(memory.as_mut_ptr().cast(), len) };
}

/// Everything that this program and those that it starts complain about goes into a file.
pub fn redirect_output(file: &impl AsRawFd) -> io::Result<()> {
    let fd = file.as_raw_fd();
    for output in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        // SAFETY: both numbers stay what they are, and only point to another file.
        checked(|| unsafe { libc::dup2(fd, output) as isize })?;
    }
    Ok(())
}

/// Sends a message to `seat`.
pub fn send(socket: &impl AsRawFd, message: &[u8]) -> io::Result<()> {
    let (fd, start, len) = (socket.as_raw_fd(), message.as_ptr().cast(), message.len());
    // SAFETY: the message is there until the call returns.
    checked(|| unsafe { libc::send(fd, start, len, libc::MSG_NOSIGNAL) }).map(|_| ())
}

/// Answers with a line, and an open file that the other one can keep.
pub fn send_file(
    socket: &impl AsRawFd,
    text: &[u8],
    file: Option<BorrowedFd>,
) -> io::Result<usize> {
    let mut control = [0u64; 4];
    let mut part = libc::iovec {
        iov_base: text.as_ptr().cast_mut().cast(),
        iov_len: text.len(),
    };
    // SAFETY: the structure may consist of zeros, and all it points to lives longer than the call.
    // The control data has room for more than the one number.
    unsafe {
        let mut message: libc::msghdr = mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        if let Some(file) = file {
            message.msg_control = control.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(4) as _;
            let header = libc::CMSG_FIRSTHDR(&raw const message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(4) as _;
            let place = libc::CMSG_DATA(header).cast::<libc::c_int>();
            place.write_unaligned(file.as_raw_fd());
        }
        let fd = socket.as_raw_fd();
        let flags = libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT;
        checked(|| libc::sendmsg(fd, &raw const message, flags))
    }
}

/// Reads whole numbers, and returns how many there were.
pub fn read_words(file: &impl AsRawFd, words: &mut [u64]) -> io::Result<usize> {
    let (fd, len) = (file.as_raw_fd(), size_of_val(words));
    // SAFETY: any bytes are numbers.
    let len = checked(|| unsafe { libc::read(fd, words.as_mut_ptr().cast(), len) })?;
    Ok(len / 8)
}

/// Fills pixels from a place in a file. What is behind its end stays as it was.
pub fn read_pixels(file: BorrowedFd, offset: u64, pixels: &mut [u32]) -> io::Result<()> {
    let len = size_of_val(pixels);
    let start = pixels.as_mut_ptr().cast::<u8>();
    let mut done = 0;
    while done < len {
        let at = (offset + done as u64) as libc::off_t;
        // SAFETY: what is left of the pixels starts there, and any bytes are pixels.
        let count = checked(|| unsafe {
            libc::pread(file.as_raw_fd(), start.add(done).cast(), len - done, at)
        })?;
        if count == 0 {
            break;
        }
        done += count;
    }
    Ok(())
}

/// Receives a message with one open file.
pub fn receive_file(socket: &impl AsRawFd) -> io::Result<Option<(String, OwnedFd)>> {
    let mut text = [0u8; 128];
    let mut control = [0u64; 4];
    let mut part = libc::iovec {
        iov_base: text.as_mut_ptr().cast(),
        iov_len: text.len(),
    };
    // SAFETY: the structure may consist of zeros, and all it points to lives longer than the call.
    // The kernel puts at most one open file into the control data, because there is no space for
    // a third number, and a second one is closed below.
    unsafe {
        let mut message: libc::msghdr = mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(4) as _;
        let flags = libc::MSG_DONTWAIT | CLOSE_ON_EXEC;
        let fd = socket.as_raw_fd();
        let len = checked(|| libc::recvmsg(fd, &raw mut message, flags))?;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        let is_file = !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS;
        if !is_file {
            return Ok(None);
        }
        let number = libc::CMSG_DATA(header)
            .cast::<libc::c_int>()
            .read_unaligned();
        let file = OwnedFd::from_raw_fd(number);
        Ok(Some((
            String::from_utf8_lossy(&text[..len]).into_owned(),
            file,
        )))
    }
}

/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
pub fn memory(_: &CStr) -> io::Result<OwnedFd> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A new file that is only in memory.
#[cfg(target_os = "linux")]
pub fn memory(name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: the name ends with a zero, and the number is that of a new file.
    unsafe {
        let file = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC);
        if file < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(file))
    }
}

/// Waits until one of the files can be read, or for some time. Returns which ones can.
pub fn wait(files: &[BorrowedFd], millis: Option<u32>) -> io::Result<Vec<bool>> {
    let mut polls: Vec<libc::pollfd> = files
        .iter()
        .map(|file| libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout = millis.map_or(-1, |millis| millis.min(i32::MAX as u32) as i32);
    // SAFETY: the list has this length.
    let result = unsafe { libc::poll(polls.as_mut_ptr(), polls.len() as _, timeout) };
    if result < 0 {
        let error = io::Error::last_os_error();
        // The caller looks again anyway.
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        polls.iter_mut().for_each(|poll| poll.revents = 0);
    }
    Ok(polls.iter().map(|poll| poll.revents != 0).collect())
}
