//! Writes the networks that the service knows into their file, which only root can. The service itself
//! reads what strangers send through the air, and therefore has no rights.

use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use ristux_programs::describe;
use ristux_wifi::saved::{FILE, Saved};

/// More than a file with many networks has.
const LONGEST: u64 = 1 << 20;
/// A disk can take some time.
const PATIENCE: Duration = Duration::from_secs(20);

/// The process that writes, for the service.
pub struct Keeper(UnixStream);

impl Keeper {
    /// Has to be called as root. The process ends with the service.
    pub fn start() -> io::Result<Self> {
        let (own, other) = UnixStream::pair()?;
        own.set_read_timeout(Some(PATIENCE))?;
        let mut command = Command::new(env::current_exe()?);
        command.arg("keep").env_clear().current_dir("/");
        command.stdin(Stdio::from(OwnedFd::from(other))).stdout(Stdio::null());
        command.spawn()?;
        Ok(Self(own))
    }

    /// Returns when the file is there.
    pub fn save(&mut self, saved: &Saved) -> io::Result<()> {
        let mut text = saved.to_text().into_bytes();
        text.push(0);
        self.0.write_all(&text)?;
        let mut answer = [0];
        self.0.read_exact(&mut answer)?;
        match answer {
            [1] => Ok(()),
            _ => Err(io::Error::other("it could not be written")),
        }
    }
}

/// The process itself. The other one may be in the hands of a stranger, so only networks get into the
/// file, and nothing else.
pub fn run() -> io::Result<()> {
    let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut answers = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    loop {
        let mut text = Vec::new();
        input.by_ref().take(LONGEST).read_until(0, &mut text)?;
        if text.pop() != Some(0) {
            // The service has ended, or says too much.
            return Ok(());
        }
        let saved = Saved::parse(&String::from_utf8_lossy(&text));
        let result = saved.write(Path::new(FILE));
        if let Err(err) = &result {
            eprintln!("wifi: {FILE}: {}", describe(err));
        }
        answers.write_all(&[u8::from(result.is_ok())])?;
    }
}
