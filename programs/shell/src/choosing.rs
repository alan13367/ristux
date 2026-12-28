//! Lets the user choose files in the window with files, as `files --choose` does it.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum What {
    Open,
    /// A name that a file will get.
    Save,
    Directory,
}

pub struct Chooser(Child);

impl Chooser {
    /// `place` is a directory, or the name that is suggested for a file.
    pub fn new(what: What, title: &str, place: Option<&Path>) -> io::Result<Self> {
        let what = match what {
            What::Open => "open",
            What::Save => "save",
            What::Directory => "directory",
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let place = place.map(Path::to_path_buf).or(home).unwrap_or_else(|| "/".into());
        let mut command = Command::new("/bin/files");
        command.args(["--choose", what, &format!("--title={title}")]).arg(place);
        let command = command.stdin(Stdio::null()).stdout(Stdio::piped());
        command.spawn().map(Self)
    }

    /// Can be read once the user has decided.
    pub fn file(&self) -> Option<BorrowedFd<'_>> {
        self.0.stdout.as_ref().map(AsFd::as_fd)
    }

    /// What was chosen, or nothing. The window says nothing until it ends.
    pub fn finish(self) -> Vec<PathBuf> {
        let output = self.0.wait_with_output().map(|it| it.stdout).unwrap_or_default();
        let text = String::from_utf8_lossy(&output);
        let paths = text.split('\0').filter(|path| !path.is_empty());
        paths.map(PathBuf::from).collect()
    }
}
