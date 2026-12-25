//! Messages between processes, which can have open files with them.

use std::{
    io::{self, Error, ErrorKind, Read},
    mem,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    ptr,
};

pub const MOST_FILES: usize = 3;
const LONGEST: usize = 1 << 20;
const CONTROL: usize = 8;

pub struct Message {
    pub kind: u8,
    pub data: Vec<u8>,
    pub files: Vec<OwnedFd>,
}

/// Sends a message. Other threads must not do it at the same time.
pub fn send(socket: &UnixStream, kind: u8, data: &[u8], files: &[BorrowedFd]) -> io::Result<()> {
    assert!(files.len() <= MOST_FILES);
    let mut bytes = (data.len() as u32).to_be_bytes().to_vec();
    bytes.push(kind);
    bytes.extend(data);
    let mut control = [0u64; CONTROL];
    let len = mem::size_of_val(files) as u32;
    let mut sent = 0;
    while sent < bytes.len() {
        let rest = &bytes[sent..];
        let mut part = libc::iovec {
            iov_base: rest.as_ptr().cast_mut().cast(),
            iov_len: rest.len(),
        };
        // SAFETY: The structure may consist of zeros, all it points to lives longer than the
        // call, and there is room for the files.
        let count = unsafe {
            let mut message: libc::msghdr = mem::zeroed();
            message.msg_iov = &raw mut part;
            message.msg_iovlen = 1;
            if sent == 0 && !files.is_empty() {
                message.msg_control = control.as_mut_ptr().cast();
                message.msg_controllen = libc::CMSG_SPACE(len) as _;
                let header = libc::CMSG_FIRSTHDR(&raw const message);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(len) as _;
                let to = libc::CMSG_DATA(header).cast::<BorrowedFd>();
                ptr::copy_nonoverlapping(files.as_ptr(), to, files.len());
            }
            libc::sendmsg(socket.as_raw_fd(), &raw const message, 0)
        };
        match count {
            0.. => sent += count as usize,
            _ if Error::last_os_error().kind() == ErrorKind::Interrupted => {}
            _ => return Err(Error::last_os_error()),
        }
    }
    Ok(())
}

/// Waits for the next message. The other process may be one that somebody has taken over.
pub fn receive(socket: &UnixStream) -> io::Result<Message> {
    let mut head = [0u8; 5];
    let mut control = [0u64; CONTROL];
    let mut files = Vec::new();
    let mut part = libc::iovec {
        iov_base: head.as_mut_ptr().cast(),
        iov_len: head.len(),
    };
    // SAFETY: As above. Each number is that of a file that is ours now.
    let count = unsafe {
        let mut message: libc::msghdr = mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE((MOST_FILES * 4) as u32) as _;
        let count = loop {
            let count = libc::recvmsg(socket.as_raw_fd(), &raw mut message, CLOSE_ON_EXEC);
            if count >= 0 || Error::last_os_error().kind() != ErrorKind::Interrupted {
                break count;
            }
        };
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        if count > 0
            && !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
        {
            let len = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            for at in 0..len / mem::size_of::<RawFd>() {
                let number = libc::CMSG_DATA(header)
                    .cast::<RawFd>()
                    .add(at)
                    .read_unaligned();
                files.push(OwnedFd::from_raw_fd(number));
            }
        }
        count
    };
    let count = usize::try_from(count).map_err(|_| Error::last_os_error())?;
    if count == 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    let mut input = socket;
    input.read_exact(&mut head[count..])?;
    let [a, b, c, d, kind] = head;
    let len = u32::from_be_bytes([a, b, c, d]) as usize;
    if len > LONGEST {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    Ok(Message { kind, data, files })
}

#[cfg(target_os = "linux")]
const CLOSE_ON_EXEC: libc::c_int = libc::MSG_CMSG_CLOEXEC;
/// Only the tests run elsewhere.
#[cfg(not(target_os = "linux"))]
const CLOSE_ON_EXEC: libc::c_int = 0;

#[cfg(test)]
mod tests {
    use std::{io::Write, os::fd::AsFd};

    use super::*;

    #[test]
    fn files_come_with_messages() {
        let (one, other) = UnixStream::pair().unwrap();
        let (mut a, b) = UnixStream::pair().unwrap();
        send(&one, 7, b"with a file", &[b.as_fd(), one.as_fd()]).unwrap();
        send(&one, 8, &[1; 3000], &[]).unwrap();
        drop(b);
        let mut message = receive(&other).unwrap();
        assert_eq!(
            (message.kind, &message.data[..], message.files.len()),
            (7, &b"with a file"[..], 2)
        );
        a.write_all(b"x").unwrap();
        let mut byte = [0];
        UnixStream::from(message.files.remove(0))
            .read_exact(&mut byte)
            .unwrap();
        assert_eq!(byte, *b"x");
        let message = receive(&other).unwrap();
        assert_eq!(
            (message.kind, message.data.len(), message.files.len()),
            (8, 3000, 0)
        );
        one.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(receive(&other).is_err());
    }
}
