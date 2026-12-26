//! What programs with windows need: the bus over which they find each other, and fonts.
//!
//! A second start of a browser asks the first one over D-Bus to open the page. Each system has such
//! a bus, for each session on the desktop. It starts with the first program and ends with the
//! desktop. Programs of Ristux do not use it, but `portal` answers there for the desktop: it lets
//! people choose files for these programs, among others.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, OpenOptionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{Result, failed, own_home, sandbox};

/// How this program is started when it takes care of the bus.
pub const KEEP_BUS: &[u8] = b"--keep-bus";
/// Where programs find out how to play sound. ALSA has a part for the interface of Ristux, so they
/// need no server for it, and what several play is mixed by the kernel.
pub const SOUND_SETTINGS: (&str, &str) = (
    "etc/asound.conf",
    "# Written by the command linux of Ristux.
pcm.!default {
    type plug
    slave.pcm {
        type oss
        device /dev/dsp
    }
}
ctl.!default {
    type oss
    device /dev/mixer
}
",
);
const SOUND_LIBRARY: &str = "libasound.so.2";
const SOUND_PLUGIN: &str = "alsa-lib/libasound_module_pcm_oss.so";
/// Where Alpine and Debian have libraries.
const LIBRARIES: [&str; 2] = ["usr/lib", "usr/lib/x86_64-linux-gnu"];
const DAEMON: &str = "usr/bin/dbus-daemon";
const PORTAL: &str = "/bin/portal";
/// So that toolkits ask the portal, which they otherwise only do in sandboxes that they know.
const USE_PORTAL: [(&str, &str); 2] = [
    ("GTK_USE_PORTAL", "1"),
    ("QT_QPA_PLATFORMTHEME", "xdgdesktopportal"),
];
const MOST_WAITING: Duration = Duration::from_secs(5);

/// The socket of the desktop that can show windows, if there is one.
pub fn desktop() -> Option<PathBuf> {
    let directory = PathBuf::from(env::var_os("XDG_RUNTIME_DIR")?);
    let socket = directory.join(env::var_os("WAYLAND_DISPLAY")?);
    socket.exists().then_some(socket)
}

/// The directory for downloads of the user, which programs with windows share.
pub fn downloads() -> Option<PathBuf> {
    let place = Path::new(&env::var_os("HOME")?).join("Downloads");
    fs::create_dir_all(&place).ok()?;
    fs::canonicalize(place).ok()
}

/// The directory that holds the socket of the bus. Other users cannot look into it.
fn directory(root: &Path) -> Result<PathBuf> {
    let place = env::var_os("XDG_RUNTIME_DIR").ok_or("there is no XDG_RUNTIME_DIR")?;
    let mut name = OsString::from("linux-");
    name.push(root.file_name().unwrap_or_default());
    let place = Path::new(&place).join(name);
    match fs::DirBuilder::new().mode(0o700).create(&place) {
        Err(err) if err.kind() != io::ErrorKind::AlreadyExists => Err(failed(&place)(err)),
        _ => fs::canonicalize(&place).map_err(failed(&place)),
    }
}

/// The socket of the portal, which is not in the directory of the bus because the programs could
/// change that, and the directory with the files that people choose.
fn portal(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let mut socket = directory(root)?.into_os_string();
    socket.push(".portal");
    let mut documents = own_home(root)?.into_os_string();
    documents.push(".documents");
    Ok((socket.into(), documents.into()))
}

fn option(name: &str, value: impl AsRef<OsStr>) -> OsString {
    let mut option = OsString::from(name);
    option.push(value);
    option
}

/// Waits until somebody listens at a socket.
fn wait_for(socket: &Path) -> bool {
    let start = Instant::now();
    while UnixStream::connect(socket).is_err() {
        if start.elapsed() > MOST_WAITING {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

fn address(directory: &Path) -> OsString {
    let mut address = OsString::from("unix:path=");
    address.push(directory.join("bus"));
    address
}

/// Lets the command use the bus, and starts it if nobody has. Most programs also work without.
pub fn add_bus(root: &Path, command: &mut Command) -> Result<()> {
    if !root.join(DAEMON).exists() {
        return Ok(());
    }
    let directory = directory(root)?;
    let bus = directory.join("bus");
    let (socket, documents) = portal(root)?;
    if UnixStream::connect(&bus).is_err() {
        // One from before would be a sign that the new one is ready.
        let _ = fs::remove_file(&socket);
        let mut keeper = Command::new("/bin/linux");
        keeper
            .arg(OsStr::from_bytes(KEEP_BUS))
            .arg(root)
            .current_dir("/")
            // It is the connection of one program, and what this starts needs others.
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: this call is allowed between `fork` and `exec`.
        unsafe {
            keeper.pre_exec(|| match libc::setsid() {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        keeper.spawn().map_err(failed(Path::new("/bin/linux")))?;
        if !wait_for(&bus) {
            return Err("D-Bus did not start".into());
        }
    }
    // Only the socket: a rule for its directory would be for files.
    command
        .arg(option("--write=", bus))
        .env("DBUS_SESSION_BUS_ADDRESS", address(&directory));
    if !wait_for(&socket) {
        return Err(
            "programs cannot let you choose files, because the portal did not start".into(),
        );
    }
    command
        .arg(option("--portal=", socket))
        .arg(option("--read=", documents))
        .envs(USE_PORTAL);
    Ok(())
}

/// Runs the bus until the desktop ends.
pub fn keep_bus(root: &Path) -> Result<()> {
    let directory = directory(root)?;
    let lock = directory.join("lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock)
        .map_err(failed(&lock))?;
    // SAFETY: the file is open.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        // Two programs started at the same time, and the other one was first.
        return Ok(());
    }
    let socket = desktop().ok_or("there is no desktop")?;
    let mut desktop = UnixStream::connect(&socket).map_err(failed(&socket))?;

    let mut command = sandbox(root, true);
    for (name, value) in [("--home=", &own_home(root)?), ("--write=", &directory)] {
        command.arg(option(name, value));
    }
    command
        .args(["--windows", "--"])
        .arg(Path::new("/").join(DAEMON))
        .args(["--session", "--nofork", "--nopidfile", "--nosyslog"])
        .arg(option("--address=", address(&directory)))
        .env("DBUS_SESSION_BUS_ADDRESS", address(&directory));
    let mut child = command.spawn().map_err(failed(Path::new("/bin/sandbox")))?;
    let bus = directory.join("bus");
    if wait_for(&bus) {
        let (socket, documents) = portal(root)?;
        let portal = Command::new(PORTAL)
            .arg(option("--bus=", bus))
            .arg(option("--socket=", socket))
            .arg(option("--documents=", documents))
            .spawn();
        // It ends with the bus.
        let mut portal = portal.map_err(failed(Path::new(PORTAL)))?;
        thread::spawn(move || portal.wait());
    }
    let pid = child.id() as libc::pid_t;
    thread::spawn(move || {
        // The desktop says nothing to somebody who asks for nothing, so this waits for its end.
        let mut data = [0; 64];
        while desktop.read(&mut data).is_ok_and(|len| len > 0) {}
        // SAFETY: this only sends a signal, which ends everything in the sandbox.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    });
    child.wait().map_err(failed(Path::new("/bin/sandbox")))?;
    Ok(())
}

/// The packages that programs with windows need, but do not ask for. Without fonts, they show
/// boxes instead of letters, and without the plugin they are silent.
pub fn missing(root: &Path) -> Vec<&'static str> {
    let is_alpine = root.join("sbin/apk").exists();
    let has_some =
        |place: &str| fs::read_dir(root.join(place)).is_ok_and(|mut it| it.next().is_some());
    if !has_some("usr/share/applications") {
        return Vec::new();
    }
    let mut missing = Vec::new();
    if !root.join(DAEMON).exists() {
        missing.push(if is_alpine { "dbus" } else { "dbus-daemon" });
    }
    if !has_some("usr/share/fonts") {
        missing.push(if is_alpine {
            "font-dejavu"
        } else {
            "fonts-dejavu-core"
        });
    }
    let has = |name: &str| {
        let mut places = LIBRARIES.iter();
        places.any(|place| root.join(place).join(name).exists())
    };
    if has(SOUND_LIBRARY) && !has(SOUND_PLUGIN) {
        missing.push(if is_alpine {
            "alsa-plugins"
        } else {
            "libasound2-plugins"
        });
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_systems_with_windows_need_more() {
        let root = env::temp_dir().join(format!("linux-windows-{}", std::process::id()));
        let make = |place: &str| {
            let place = root.join(place);
            fs::create_dir_all(place.parent().unwrap()).unwrap();
            fs::write(place, "").unwrap();
        };
        make("etc/os-release");
        assert!(missing(&root).is_empty());
        make("usr/share/applications/a.desktop");
        assert_eq!(missing(&root), ["dbus-daemon", "fonts-dejavu-core"]);
        make("sbin/apk");
        assert_eq!(missing(&root), ["dbus", "font-dejavu"]);
        make(DAEMON);
        make("usr/share/fonts/a.ttf");
        make("usr/lib/libasound.so.2");
        assert_eq!(missing(&root), ["alsa-plugins"]);
        make("usr/lib/alsa-lib/libasound_module_pcm_oss.so");
        assert!(missing(&root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
