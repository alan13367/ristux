//! `bwrap` of bubblewrap, for programs that start others in a sandbox with it.
//!
//! On Linux it makes name spaces, and mounts everything that the command may see into them. Here it
//! makes a sandbox of Ristux, which shows the same. What the options name comes in the same order,
//! and what comes later covers what was there.

mod options;

use std::{
    env,
    fs::{self, DirBuilder, File},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
    sync::atomic::{AtomicI32, Ordering},
};

use options::{Bind, Options, Step};
use ristux_programs::{
    describe,
    sandbox::{Limit, READ, RUN, Sandbox, WRITE},
};

type Result<T> = std::result::Result<T, String>;

const ALL: usize = READ | WRITE | RUN;
/// What `--dev` shows.
const DEVICES: [&str; 8] = [
    "null", "zero", "full", "random", "urandom", "tty", "ptmx", "pts",
];
const LINKS: [&str; 4] = ["fd", "stdin", "stdout", "stderr"];

/// The signal that ended the wait for the command.
static TOLD: AtomicI32 = AtomicI32::new(0);
/// The process of the command.
static CHILD: AtomicI32 = AtomicI32::new(0);

/// Ends the command, so that the wait for it ends, too.
extern "C" fn note_signal(signal: i32) {
    TOLD.store(signal, Ordering::SeqCst);
    let pid = CHILD.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: `kill` may be called in a handler. The process is there until it was waited for.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Something that covers a place inside.
struct Cover {
    /// Where the command sees it.
    inside: PathBuf,
    /// The place outside that is covered, or nothing for the root.
    place: Option<PathBuf>,
    /// What is there instead.
    real: PathBuf,
    rights: usize,
    kind: Kind,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Usual,
    /// Made for this command, so that anything can be made there.
    Own,
    Devices,
}

/// Where the command finds what.
struct View {
    /// A directory for everything that is made for the command, which goes away with it.
    own: PathBuf,
    count: usize,
    covers: Vec<Cover>,
    /// Directories whose changes are kept in others.
    layers: Vec<(PathBuf, PathBuf)>,
}

fn problem(what: &str, place: &Path) -> impl Fn(io::Error) -> String + use<> {
    let text = format!("{what} {}", place.display());
    move |err| format!("{text}: {}", describe(&err))
}

/// The path without `.` and `..`, beginning with `/`.
fn normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => normal.push(name),
            Component::ParentDir => {
                normal.pop();
            }
            _ => {}
        }
    }
    normal
}

fn set_mode(place: &Path, mode: u32) -> Result<()> {
    let result = fs::set_permissions(place, fs::Permissions::from_mode(mode));
    result.map_err(problem("Can't chmod", place))
}

impl View {
    fn new() -> Result<Self> {
        let mut number = std::process::id();
        let own = loop {
            let place = PathBuf::from(format!("/tmp/bwrap-{number}"));
            match DirBuilder::new().mode(0o700).create(&place) {
                Ok(()) => break place,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    number = number.wrapping_add(1 << 22);
                }
                Err(err) => return Err(problem("Can't mkdir", &place)(err)),
            }
        };
        let mut view = Self {
            own,
            count: 0,
            covers: Vec::new(),
            layers: Vec::new(),
        };
        // At first there is an empty directory.
        let root = view.new_directory(0o755)?;
        view.covers.push(Cover {
            inside: "/".into(),
            place: None,
            real: root,
            rights: ALL,
            kind: Kind::Own,
        });
        Ok(view)
    }

    fn new_name(&mut self) -> PathBuf {
        self.count += 1;
        self.own.join(self.count.to_string())
    }

    fn new_directory(&mut self, mode: u32) -> Result<PathBuf> {
        let place = self.new_name();
        let made = fs::create_dir(&place);
        made.map_err(problem("Can't mkdir", &place))?;
        set_mode(&place, mode)?;
        Ok(place)
    }

    /// What has a place inside, and where that is outside.
    fn find(&self, inside: &Path) -> (&Cover, PathBuf) {
        let mut covers = self.covers.iter().rev();
        // There is always one for the root.
        let cover = covers
            .find(|cover| inside.starts_with(&cover.inside))
            .unwrap_or(&self.covers[0]);
        let rest = inside.strip_prefix(&cover.inside).unwrap_or(inside);
        let place = match rest.as_os_str().is_empty() {
            true => cover.real.clone(),
            false => cover.real.join(rest),
        };
        (cover, place)
    }

    /// Makes the directories above a place, and with `is_directory` that itself.
    fn make(&self, inside: &Path, is_directory: Option<bool>, mode: u32) -> Result<PathBuf> {
        let (cover, place) = self.find(inside);
        let may_write = cover.rights & WRITE != 0;
        let refused = || io::Error::from_raw_os_error(libc::EROFS);
        if let Some(above) = place.parent().filter(|above| !above.exists()) {
            let made = match may_write {
                true => DirBuilder::new().recursive(true).mode(0o755).create(above),
                false => Err(refused()),
            };
            made.map_err(problem("Can't mkdir parents for", inside))?;
        }
        let made = match is_directory {
            None => return Ok(place),
            Some(true) if place.is_dir() => return Ok(place),
            Some(false) if place.exists() => return Ok(place),
            Some(_) if !may_write => Err(refused()),
            Some(true) => DirBuilder::new().mode(mode).create(&place),
            Some(false) => {
                let mut options = File::options();
                let options = options.write(true).create_new(true).mode(mode);
                options.open(&place).map(drop)
            }
        };
        let what = match is_directory {
            Some(true) => "Can't mkdir",
            _ => "Can't create file at",
        };
        made.map_err(problem(what, inside))?;
        Ok(place)
    }

    /// Shows something at a place, whatever was there.
    fn cover(&mut self, inside: &Path, real: PathBuf, rights: usize, kind: Kind) -> Result<()> {
        let inside = normal(inside);
        self.covers
            .retain(|cover| cover.inside == Path::new("/") || !cover.inside.starts_with(&inside));
        let place = match inside == Path::new("/") {
            true => {
                self.covers.clear();
                None
            }
            false => {
                let place = self.make(&inside, Some(real.is_dir()), 0o755)?;
                // A link stays, and what it leads to is covered.
                Some(fs::canonicalize(&place).unwrap_or(place))
            }
        };
        self.covers.push(Cover {
            inside,
            place,
            real,
            rights,
            kind,
        });
        Ok(())
    }

    fn write(&self, place: &Path, bytes: &[u8], mode: u32) -> Result<()> {
        let mut options = File::options();
        let options = options.write(true).create(true).truncate(true).mode(mode);
        let file = options.open(place);
        let written = file.and_then(|mut file| file.write_all(bytes));
        written.map_err(problem("Can't write data to file", place))?;
        set_mode(place, mode)
    }

    fn add(&mut self, step: Step) -> Result<()> {
        match step {
            Step::Bind(from, to, bind) => {
                let real = match fs::canonicalize(&from) {
                    Ok(real) => real,
                    Err(err) if bind.is_optional && err.kind() == io::ErrorKind::NotFound => {
                        return Ok(());
                    }
                    Err(err) => return Err(problem("Can't find source path", &from)(err)),
                };
                let rights = if bind.is_read_only { READ | RUN } else { ALL };
                self.cover(&to, real, rights, Kind::Usual)
            }
            Step::ReadOnly(place) => {
                let place = normal(&place);
                let mut covers = self.covers.iter_mut();
                let cover = covers.find(|cover| cover.inside == place);
                let cover = cover.ok_or_else(|| {
                    let place = place.display();
                    format!("Can't remount readonly on {place}: Unable to find \"{place}\" in mount table")
                })?;
                cover.rights &= !WRITE;
                Ok(())
            }
            Step::Processes(place) => self.cover(&place, "/proc".into(), READ, Kind::Usual),
            Step::Devices(place) => {
                self.cover(&place, "/dev".into(), READ, Kind::Devices)?;
                // Memory that programs share by a name
                let shared = self.new_directory(0o1777)?;
                self.cover(&place.join("shm"), shared, ALL, Kind::Own)
            }
            Step::Memory(place, mode) => {
                let real = self.new_directory(mode.unwrap_or(0o755))?;
                self.cover(&place, real, ALL, Kind::Own)
            }
            Step::Directory(place, mode) => {
                let mode = mode.unwrap_or(0o755);
                self.make(&normal(&place), Some(true), mode).map(drop)
            }
            Step::File(fd, place, mode, bind) => {
                let bytes = options::read_all(fd)?;
                let Some(Bind { is_read_only, .. }) = bind else {
                    let place = self.make(&normal(&place), Some(false), 0o666)?;
                    return self.write(&place, &bytes, mode.unwrap_or(0o666));
                };
                let real = self.new_name();
                self.write(&real, &bytes, mode.unwrap_or(0o600))?;
                let rights = if is_read_only { READ | RUN } else { ALL };
                self.cover(&place, real, rights, Kind::Own)
            }
            Step::Link(target, place) => {
                let inside = normal(&place);
                let place = self.make(&inside, None, 0)?;
                if fs::read_link(&place).is_ok_and(|known| known == target) {
                    return Ok(());
                }
                symlink(&target, &place).map_err(problem("Can't make symlink at", &inside))
            }
            Step::Mode(mode, place) => set_mode(&self.find(&normal(&place)).1, mode),
            Step::Overlay(from, changes, to) => {
                let real = fs::canonicalize(&from);
                let real = real.map_err(problem("Can't find source path", &from))?;
                let changes = match changes {
                    Some(changes) => changes,
                    None => self.new_directory(0o700)?,
                };
                self.layers.push((real.clone(), changes));
                self.cover(&to, real, ALL, Kind::Usual)
            }
        }
    }

    /// Makes the sandbox that shows all of it.
    fn sandbox(&self) -> Result<Sandbox> {
        let sandbox =
            Sandbox::new().map_err(|err| format!("Can't make a sandbox: {}", describe(&err)))?;
        for cover in &self.covers {
            let real = &cover.real;
            let failed = problem("Can't show", &cover.inside);
            match cover.kind {
                Kind::Devices => {
                    // Not even their names are there, except for those that every program needs.
                    sandbox.allow(real, 0, true).map_err(&failed)?;
                    let devices = DEVICES.iter().map(|name| (name, READ | WRITE, true));
                    let links = LINKS.iter().map(|name| (name, READ, false));
                    for (name, rights, follows) in devices.chain(links) {
                        match sandbox.allow(&real.join(name), rights, follows) {
                            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                                return Err(failed(err));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {
                    // Rights belong to a file, not to a place where it is shown.
                    let same = self.covers.iter().filter(|other| other.real == *real);
                    let rights = same.fold(0, |rights, other| rights | other.rights);
                    sandbox.allow(real, rights, true).map_err(&failed)?;
                }
            }
            match &cover.place {
                Some(place) if place != real => {
                    sandbox.replace(place, real).map_err(&failed)?;
                }
                Some(_) => {}
                None if real == Path::new("/") => {}
                None => sandbox.set_root(real).map_err(&failed)?,
            }
        }
        for (real, changes) in &self.layers {
            let layer = sandbox.layer(real, changes);
            layer.map_err(problem("Can't make overlay mount on", real))?;
        }
        Ok(sandbox)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.own);
    }
}

/// Lets a filter decide about the system calls of the command.
fn add_filter(bytes: &[u8]) -> io::Result<()> {
    let filters: Vec<_> = bytes
        .chunks_exact(8)
        .map(|it| libc::sock_filter {
            code: u16::from_ne_bytes([it[0], it[1]]),
            jt: it[2],
            jf: it[3],
            k: u32::from_ne_bytes([it[4], it[5], it[6], it[7]]),
        })
        .collect();
    let program = libc::sock_fprog {
        len: filters.len() as u16,
        filter: filters.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel only reads the filter.
    match unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &raw const program,
        )
    } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn change_directory(place: &Path) -> io::Result<()> {
    env::set_current_dir(place)
}

/// Becomes the command. Only returns if that is not possible.
fn become_command(options: &Options, sandbox: &Sandbox, filters: &[Vec<u8>]) -> String {
    let here = env::current_dir();
    // SAFETY: these calls only change this process, which has one thread.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
        if options.has_new_session {
            libc::setsid();
        }
    }
    if let Some(fd) = options.about {
        // SAFETY: the user gives this descriptor to this program.
        let mut file = unsafe { File::from_raw_fd(fd) };
        let _ = write!(file, "{{\n    \"child-pid\": {}\n}}\n", std::process::id());
    }
    if let Some(fd) = options.block {
        let mut byte = 0u8;
        // SAFETY: the kernel writes one byte.
        unsafe {
            libc::read(fd, (&raw mut byte).cast(), 1);
            libc::close(fd);
        }
    }
    if let Err(err) = sandbox.enter() {
        return format!("Can't enter the sandbox: {}", describe(&err));
    }
    match &options.directory {
        Some(directory) => {
            if let Err(err) = change_directory(directory) {
                return problem("Can't chdir to", directory)(err);
            }
        }
        // Where the user is, or at home, if the command can see that.
        None => {
            let home = env::var_os("HOME").map(PathBuf::from);
            let places = here.ok().into_iter().chain(home).chain(["/".into()]);
            let _ = places
                .map(|place| change_directory(&place))
                .find(io::Result::is_ok);
        }
    }
    let mut command = Command::new(&options.command[0]);
    command.args(&options.command[1..]);
    if let Some(word) = &options.first_word {
        command.arg0(word);
    }
    if options.has_no_variables {
        command.env_clear();
    }
    if let Ok(here) = env::current_dir() {
        command.env("PWD", here);
    }
    for (name, value) in &options.variables {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    for filter in filters {
        if let Err(err) = add_filter(filter) {
            return format!("prctl(PR_SET_SECCOMP): {}", describe(&err));
        }
    }
    let err = command.exec();
    let name = options.command[0].display();
    format!("execvp {name}: {}", describe(&err))
}

/// Keeps others from changing these files, as long as they ask.
fn lock(place: &Path) -> Result<File> {
    let file = File::open(place).map_err(problem("Unable to open lock file", place))?;
    // SAFETY: only numbers are in it.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_RDLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // SAFETY: the kernel reads the structure.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } {
        0 => Ok(file),
        _ => Err(problem("Unable to lock file", place)(
            io::Error::last_os_error(),
        )),
    }
}

/// Whether a program can be somebody else inside, which it cannot here.
fn check_user(options: &Options) -> Result<()> {
    // SAFETY: these always work.
    let (user, group) = unsafe { (libc::getuid(), libc::getgid()) };
    let is_same = |wanted: Option<u32>, own| wanted.is_none_or(|wanted| wanted == own);
    match is_same(options.user, user) && is_same(options.group, group) {
        true => Ok(()),
        false => Err("On Ristux, --uid and --gid can only name the user that runs bwrap".into()),
    }
}

fn wait_for(pid: i32) -> i32 {
    CHILD.store(pid, Ordering::SeqCst);
    // One that came before the line above
    if TOLD.load(Ordering::SeqCst) != 0 {
        // SAFETY: nobody has waited for this process yet.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let mut status = 0;
    // SAFETY: the kernel writes to `status`.
    while unsafe { libc::waitpid(pid, &mut status, 0) } == -1
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
    CHILD.store(0, Ordering::SeqCst);
    match TOLD.load(Ordering::SeqCst) {
        0 if libc::WIFSIGNALED(status) => 128 + libc::WTERMSIG(status),
        0 => libc::WEXITSTATUS(status),
        signal => 128 + signal,
    }
}

/// Closes descriptors that only the other process needs.
fn close(files: &[Option<i32>]) {
    for fd in files.iter().flatten() {
        // SAFETY: the user gives these descriptors to this program, and nothing else uses them.
        unsafe { libc::close(*fd) };
    }
}

fn run() -> Result<i32> {
    let Some(mut options) = options::parse(env::args_os().skip(1))? else {
        return Ok(0);
    };
    if options.command.is_empty() {
        eprint!("{}", options::HELP);
        return Ok(1);
    }
    check_user(&options)?;
    if options.ends_with_parent {
        // SAFETY: this only says which signal this process gets.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
    }
    let filters = options.filters.iter().map(|fd| {
        let bytes = options::read_all(*fd)?;
        match bytes.len() % 8 {
            0 => Ok(bytes),
            _ => Err("Invalid seccomp data, must be multiple of 8".into()),
        }
    });
    let filters = filters.collect::<Result<Vec<_>>>()?;
    // SAFETY: the handler only stores a number.
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = note_signal as *const () as usize;
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    let mut view = View::new()?;
    for step in std::mem::take(&mut options.steps) {
        view.add(step)?;
    }
    let locks = options.locks.iter();
    let locks = locks.map(|place| lock(&view.find(&normal(place)).1));
    let _locks = locks.collect::<Result<Vec<_>>>()?;
    let sandbox = view.sandbox()?;
    if options.has_no_network {
        let limited = sandbox.limit(Limit::Network, 0);
        limited.map_err(|err| format!("Can't take the network away: {}", describe(&err)))?;
    }
    // SAFETY: this program has one thread, so its child can do anything.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => return Err(format!("Can't fork: {}", io::Error::last_os_error())),
        0 => {
            // SAFETY: as above. What this program made is up to the other one.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
            }
            close(&[options.status]);
            eprintln!("bwrap: {}", become_command(&options, &sandbox, &filters));
            // SAFETY: nothing is left to do.
            unsafe { libc::_exit(1) }
        }
        _ => {}
    }
    close(&[options.about, options.block]);
    // SAFETY: the user gives this descriptor to this program.
    let mut status_file = options.status.map(|fd| unsafe { File::from_raw_fd(fd) });
    if let Some(file) = &mut status_file {
        let _ = writeln!(file, "{{ \"child-pid\": {pid} }}");
    }
    // Keys such as Ctrl-C are up to the command.
    // SAFETY: this only says what signals do.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let status = wait_for(pid);
    let _ = sandbox.end();
    if let Some(file) = &mut status_file {
        let _ = writeln!(file, "{{ \"exit-code\": {status} }}");
    }
    Ok(status)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status as u8),
        Err(why) => {
            eprintln!("bwrap: {why}");
            ExitCode::FAILURE
        }
    }
}
