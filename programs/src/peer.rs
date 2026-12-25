//! Who is at the other end of a socket, as the kernel says.

use std::{
    os::{fd::AsRawFd, unix::net::UnixStream},
    process::Command,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Peer {
    pub process: u32,
    pub user: u32,
    pub group: u32,
}

impl Peer {
    pub fn of(stream: &UnixStream) -> Option<Self> {
        const SO_PEERCRED: libc::c_int = 17;
        let mut answer = [0u32; 3];
        let mut len = size_of_val(&answer) as libc::socklen_t;
        // SAFETY: There is room for the answer, and `len` says how much.
        let result = unsafe {
            let place = (&raw mut answer).cast();
            let file = stream.as_raw_fd();
            libc::getsockopt(file, libc::SOL_SOCKET, SO_PEERCRED, place, &mut len)
        };
        let [process, user, group] = answer;
        (result == 0).then_some(Self {
            process,
            user,
            group,
        })
    }
}

/// Makes a command run in a session of its own, so that it has no terminal.
pub fn without_terminal(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: This is one system call, which may be made between `fork` and `exec`.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
}
