//! What the command line asks for, in the words of bubblewrap.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::Read,
    os::{fd::FromRawFd, unix::ffi::OsStringExt},
    path::PathBuf,
};

use crate::Result;

/// How a directory or file from outside comes in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Bind {
    pub is_read_only: bool,
    /// Whether devices work there.
    pub has_devices: bool,
    /// It can be missing.
    pub is_optional: bool,
}

/// What is made inside, in the order of the command line.
#[derive(Debug, Eq, PartialEq)]
pub enum Step {
    Bind(PathBuf, PathBuf, Bind),
    ReadOnly(PathBuf),
    Processes(PathBuf),
    Devices(PathBuf),
    Memory(PathBuf, Option<u32>),
    Directory(PathBuf, Option<u32>),
    /// The contents come from a descriptor. With rights for a bind, they are covered.
    File(i32, PathBuf, Option<u32>, Option<Bind>),
    Link(OsString, PathBuf),
    Mode(u32, PathBuf),
    /// Changes to what comes from outside stay in the second one, or are forgotten.
    Overlay(PathBuf, Option<PathBuf>, PathBuf),
}

#[derive(Debug, Default)]
pub struct Options {
    pub steps: Vec<Step>,
    pub command: Vec<OsString>,
    pub first_word: Option<OsString>,
    pub directory: Option<PathBuf>,
    /// Variables with their values, or without one to remove them.
    pub variables: Vec<(OsString, Option<OsString>)>,
    pub has_no_variables: bool,
    pub has_no_network: bool,
    pub has_new_session: bool,
    pub ends_with_parent: bool,
    pub user: Option<u32>,
    pub group: Option<u32>,
    pub locks: Vec<PathBuf>,
    /// Descriptors with filters for system calls
    pub filters: Vec<i32>,
    pub block: Option<i32>,
    pub about: Option<i32>,
    pub status: Option<i32>,
}

pub const HELP: &str = "\
usage: bwrap [OPTIONS...] [--] COMMAND [ARGS...]

Runs a command that sees only what the options give it. On Ristux this makes a sandbox; 'sandbox'
is the command with all that one can do.

    --help                       Print this help
    --version                    Print version
    --args FD                    Parse NUL-separated args from FD
    --argv0 VALUE                Set argv[0] to the value VALUE before running the command
    --unshare-all                Unshare every namespace, which takes the network away
    --share-net                  Retain the network (can only combine with --unshare-all)
    --unshare-net                Take the network away
    --unshare-user, --unshare-ipc, --unshare-pid, --unshare-uts, --unshare-cgroup
                                 These are always so
    --chdir DIR                  Change directory to DIR
    --clearenv                   Unset all environment variables
    --setenv VAR VALUE           Set an environment variable
    --unsetenv VAR               Unset an environment variable
    --lock-file DEST             Take a lock on DEST while sandbox is running
    --bind SRC DEST              Bind mount the host path SRC on DEST
    --dev-bind SRC DEST          Bind mount the host path SRC on DEST, allowing device access
    --ro-bind SRC DEST           Bind mount the host path SRC readonly on DEST
    --bind-try, --dev-bind-try, --ro-bind-try
                                 Equal to those but ignores non-existent SRC
    --bind-fd FD DEST, --ro-bind-fd FD DEST
                                 Bind the directory or path from FD on DEST
    --remount-ro DEST            Remount DEST as readonly; does not recursively remount
    --overlay-src SRC            Read files from SRC in the following overlay
    --overlay RWSRC WORKDIR DEST Mount overlayfs on DEST, with RWSRC for the changes
    --tmp-overlay DEST           Mount overlayfs on DEST, with writes going to an invisible tmpfs
    --ro-overlay DEST            Mount overlayfs read-only on DEST
    --proc DEST                  Mount new procfs on DEST
    --dev DEST                   Mount new dev on DEST
    --tmpfs DEST                 Mount new tmpfs on DEST
    --dir DEST                   Create dir at DEST
    --file FD DEST               Copy from FD to destination DEST
    --bind-data FD DEST          Copy from FD to file which is bind-mounted on DEST
    --ro-bind-data FD DEST       Copy from FD to file which is readonly bind-mounted on DEST
    --symlink SRC DEST           Create symlink at DEST with target SRC
    --seccomp FD                 Load and use seccomp rules from FD
    --add-seccomp-fd FD          Load and use seccomp rules from FD (repeatable)
    --block-fd FD                Block on FD until some data to read is available
    --info-fd FD                 Write information about the running container to FD
    --json-status-fd FD          Write container status to FD as multiple JSON documents
    --new-session                Create a new terminal session
    --die-with-parent            Kills with SIGKILL child process (COMMAND) when bwrap or its parent dies
    --perms OCTAL                Set permissions of next argument
    --size BYTES                 Accepted, but nothing is limited
    --chmod OCTAL PATH           Change permissions of PATH
";

/// How many arguments an option has. Those that are not here are unknown.
const COUNTS: [(&str, usize); 72] = [
    ("--help", 0),
    ("--version", 0),
    ("--args", 1),
    ("--argv0", 1),
    ("--level-prefix", 0),
    ("--unshare-all", 0),
    ("--share-net", 0),
    ("--unshare-user", 0),
    ("--unshare-user-try", 0),
    ("--unshare-ipc", 0),
    ("--unshare-pid", 0),
    ("--unshare-net", 0),
    ("--unshare-uts", 0),
    ("--unshare-cgroup", 0),
    ("--unshare-cgroup-try", 0),
    ("--userns", 1),
    ("--userns2", 1),
    ("--disable-userns", 0),
    ("--assert-userns-disabled", 0),
    ("--pidns", 1),
    ("--uid", 1),
    ("--gid", 1),
    ("--hostname", 1),
    ("--chdir", 1),
    ("--clearenv", 0),
    ("--setenv", 2),
    ("--unsetenv", 1),
    ("--lock-file", 1),
    ("--sync-fd", 1),
    ("--bind", 2),
    ("--bind-try", 2),
    ("--dev-bind", 2),
    ("--dev-bind-try", 2),
    ("--ro-bind", 2),
    ("--ro-bind-try", 2),
    ("--bind-fd", 2),
    ("--ro-bind-fd", 2),
    ("--remount-ro", 1),
    ("--overlay-src", 1),
    ("--overlay", 3),
    ("--tmp-overlay", 1),
    ("--ro-overlay", 1),
    ("--exec-label", 1),
    ("--file-label", 1),
    ("--proc", 1),
    ("--dev", 1),
    ("--tmpfs", 1),
    ("--mqueue", 1),
    ("--dir", 1),
    ("--file", 2),
    ("--bind-data", 2),
    ("--ro-bind-data", 2),
    ("--symlink", 2),
    ("--seccomp", 1),
    ("--add-seccomp-fd", 1),
    ("--block-fd", 1),
    ("--userns-block-fd", 1),
    ("--info-fd", 1),
    ("--json-status-fd", 1),
    ("--new-session", 0),
    ("--die-with-parent", 0),
    ("--as-pid-1", 0),
    ("--cap-add", 1),
    ("--cap-drop", 1),
    ("--perms", 1),
    ("--size", 1),
    ("--chmod", 2),
    ("--not-a-security-boundary", 0),
    ("--unshare-time", 0),
    ("--unshare-time-try", 0),
    ("--no-new-privs", 0),
    ("--ro-tmpfs", 1),
];

/// Reads what is behind a descriptor to its end, and closes it.
pub fn read_all(fd: i32) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    // SAFETY: the user gives this descriptor to this program, and nothing else uses it.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.read_to_end(&mut bytes)
        .map_err(|err| format!("Can't read from fd {fd}: {}", crate::describe(&err)))?;
    Ok(bytes)
}

fn octal(option: &str, text: &OsStr) -> Result<u32> {
    let mode = text
        .to_str()
        .and_then(|text| u32::from_str_radix(text, 8).ok());
    let mode = mode.filter(|mode| *mode <= 0o7777);
    mode.ok_or_else(|| format!("{option} takes an octal argument <= 07777"))
}

/// Returns nothing if the user only wanted to read something.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Option<Options>> {
    let mut options = Options::default();
    // The last one is what comes next.
    let mut args: Vec<_> = args.into_iter().collect();
    args.reverse();
    let mut shares_network = false;
    let mut mode = None;
    let mut below = Vec::new();
    while let Some(word) = args.pop() {
        let Some(name) = word.to_str().filter(|word| word.starts_with("--")) else {
            if word.as_encoded_bytes().starts_with(b"-") {
                return Err(format!("Unknown option {}", word.display()));
            }
            args.push(word);
            break;
        };
        if name == "--" {
            break;
        }
        let known = COUNTS.iter().find(|(known, _)| *known == name);
        let count = known.ok_or_else(|| format!("Unknown option {name}"))?.1;
        if args.len() < count {
            return Err(match count {
                1 => format!("{name} takes an argument"),
                2 => format!("{name} takes two arguments"),
                _ => format!("{name} takes three arguments"),
            });
        }
        let mut next = || args.pop().unwrap_or_default();
        let (first, second, third) = match count {
            0 => Default::default(),
            1 => (next(), OsString::new(), OsString::new()),
            2 => (next(), next(), OsString::new()),
            _ => (next(), next(), next()),
        };
        let number = || {
            let number = first.to_str().and_then(|text| text.parse::<i32>().ok());
            number
                .filter(|number| *number >= 0)
                .ok_or_else(|| match name {
                    "--uid" | "--gid" => format!("Invalid {}: {}", &name[2..], first.display()),
                    _ => format!("Invalid fd: {}", first.display()),
                })
        };
        let path = PathBuf::from;
        let is_optional = name.ends_with("-try");
        let bind = Bind {
            is_read_only: name.starts_with("--ro-"),
            has_devices: name.starts_with("--dev-"),
            is_optional,
        };
        match name {
            "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "--version" => {
                println!("bubblewrap 0.11.0");
                return Ok(None);
            }
            "--args" => {
                let bytes = read_all(number()?)?;
                let words = bytes.strip_suffix(b"\0").unwrap_or(&bytes);
                let words = words.split(|byte| *byte == 0).rev();
                if !bytes.is_empty() {
                    args.extend(words.map(|word| OsString::from_vec(word.into())));
                }
            }
            "--argv0" => options.first_word = Some(first),
            "--unshare-all" | "--unshare-net" => options.has_no_network = true,
            "--share-net" => shares_network = true,
            "--uid" => options.user = Some(number()? as u32),
            "--gid" => options.group = Some(number()? as u32),
            "--chdir" => options.directory = Some(first.into()),
            "--clearenv" => {
                options.has_no_variables = true;
                options.variables.clear();
            }
            "--setenv" => options.variables.push((first, Some(second))),
            "--unsetenv" => options.variables.push((first, None)),
            "--lock-file" => options.locks.push(first.into()),
            "--bind" | "--bind-try" | "--dev-bind" | "--dev-bind-try" | "--ro-bind"
            | "--ro-bind-try" => {
                options
                    .steps
                    .push(Step::Bind(path(first), path(second), bind));
            }
            "--bind-fd" | "--ro-bind-fd" => {
                let from = path(format!("/proc/self/fd/{}", number()?).into());
                options.steps.push(Step::Bind(from, path(second), bind));
            }
            "--remount-ro" => options.steps.push(Step::ReadOnly(first.into())),
            "--overlay-src" => below.push(path(first)),
            "--overlay" | "--tmp-overlay" | "--ro-overlay" => {
                let (Some(from), true) = (below.pop(), below.is_empty()) else {
                    return Err(format!("{name} works with one --overlay-src on Ristux"));
                };
                options.steps.push(match name {
                    "--overlay" => Step::Overlay(from, Some(path(first)), path(third)),
                    "--tmp-overlay" => Step::Overlay(from, None, path(first)),
                    _ => Step::Bind(from, path(first), bind),
                });
            }
            "--proc" => options.steps.push(Step::Processes(first.into())),
            "--dev" => options.steps.push(Step::Devices(first.into())),
            "--tmpfs" => options.steps.push(Step::Memory(first.into(), mode.take())),
            "--dir" => options
                .steps
                .push(Step::Directory(first.into(), mode.take())),
            "--file" | "--bind-data" | "--ro-bind-data" => {
                let bind = Some(bind).filter(|_| name != "--file");
                let step = Step::File(number()?, path(second), mode.take(), bind);
                options.steps.push(step);
            }
            "--symlink" => options.steps.push(Step::Link(first, second.into())),
            "--chmod" => {
                let mode = octal(name, &first)?;
                options.steps.push(Step::Mode(mode, second.into()));
            }
            "--perms" => {
                mode = Some(octal(name, &first)?);
                continue;
            }
            "--seccomp" => options.filters = vec![number()?],
            "--add-seccomp-fd" => options.filters.push(number()?),
            "--block-fd" => options.block = Some(number()?),
            "--info-fd" => options.about = Some(number()?),
            "--json-status-fd" => options.status = Some(number()?),
            "--new-session" => options.has_new_session = true,
            "--die-with-parent" => options.ends_with_parent = true,
            "--size" => continue,
            "--mqueue" | "--userns" | "--userns2" | "--pidns" | "--exec-label" | "--file-label"
            | "--userns-block-fd" | "--level-prefix" | "--ro-tmpfs" => {
                return Err(format!("{name} is not supported on Ristux"));
            }
            // What the others ask for is always so, or has no meaning here.
            _ => {}
        }
        if mode.is_some() {
            return Err("--perms must be followed by an option that creates a file".into());
        }
    }
    options.has_no_network &= !shares_network;
    args.reverse();
    options.command = args;
    Ok(Some(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Options> {
        parse(line.split(' ').map(OsString::from)).map(Option::unwrap)
    }

    #[test]
    fn usual() {
        let options = parsed(
            "--ro-bind / / --dev /dev --perms 0700 --tmpfs /tmp --bind-try /a /b --unshare-all \
             --setenv A b --chdir /b -- ls --help",
        );
        let options = options.unwrap();
        assert_eq!(options.command, ["ls", "--help"]);
        assert!(options.has_no_network);
        assert_eq!(options.steps.len(), 4);
        assert_eq!(options.steps[2], Step::Memory("/tmp".into(), Some(0o700)));
        let bind = Bind {
            is_optional: true,
            ..Bind::default()
        };
        assert_eq!(options.steps[3], Step::Bind("/a".into(), "/b".into(), bind));
        assert!(
            !parsed("--unshare-all --share-net ls")
                .unwrap()
                .has_no_network
        );
    }

    #[test]
    fn mistakes() {
        for (line, wanted) in [
            ("--what", "Unknown option --what"),
            ("-x ls", "Unknown option -x"),
            ("--bind /a", "--bind takes two arguments"),
            ("--chdir", "--chdir takes an argument"),
            (
                "--perms 9 --dir /a",
                "--perms takes an octal argument <= 07777",
            ),
            ("--seccomp x ls", "Invalid fd: x"),
        ] {
            assert_eq!(parsed(line).unwrap_err(), wanted);
        }
    }
}
