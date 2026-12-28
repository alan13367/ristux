#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use core::{ffi::CStr, ptr};
use ristux_userland::{installer_support as inst, installer_support::cstr, sys};

/// Whether the system runs from the installer, in memory.
fn is_live() -> bool {
    let Some(cmdline) = inst::read_file(b"/proc/cmdline") else {
        return false;
    };
    cmdline
        .split(|byte| byte.is_ascii_whitespace())
        .any(|part| part == b"ristux.mode=live")
}

/// Opens a terminal as the standard files. When a session ends, those that were open
/// before are dead.
fn open_console(path: &[u8]) {
    const O_RDWR: i32 = 2;
    let console = sys::open(cstr(path).as_ptr(), O_RDWR, 0);
    if console < 0 {
        return;
    }
    let console = console as i32;
    for fd in 0..3 {
        if fd != console {
            let _ = sys::dup2(console, fd);
        }
    }
    if console > 2 {
        let _ = sys::close(console);
    }
}

const SIG_SETMASK: i32 = 2;
/// All that the first program listens to. They stay blocked, and `rt_sigtimedwait` takes them.
const SIGNALS: u64 = {
    let mut set = 0;
    let numbers = [
        sys::SIGCHLD,
        sys::SIGTERM,
        sys::SIGUSR1,
        sys::SIGUSR2,
        sys::SIGPWR,
    ];
    let mut index = 0;
    while index < numbers.len() {
        set |= 1 << (numbers[index] - 1);
        index += 1;
    }
    set
};

/// The terminals besides the first one, `/dev/tty2` and so on, and the process that has each.
/// They get a login when somebody goes there. Then there is one for the desktop, and one where the
/// system asks whether something may be done as root.
struct Others {
    sessions: [isize; 7],
    /// What starts services, or -1 if this system has none.
    services: isize,
}

const DESKTOP: usize = 7;
const REQUESTS: usize = 8;

impl Others {
    const fn new() -> Self {
        Self {
            sessions: [0; 7],
            services: 0,
        }
    }

    fn start(&mut self) {
        if self.services == 0 {
            self.services = start_services();
        }
        for (process, number) in self.sessions.iter_mut().zip(2..) {
            if *process <= 0 {
                let command: &[&CStr] = match number {
                    DESKTOP => &[c"/bin/seat"],
                    REQUESTS => &[c"/bin/request", c"serve"],
                    _ => &[c"/bin/login"],
                };
                *process = start_session(command, number);
            }
        }
    }
}

/// Takes the results of programs that have ended, also of those whose parents are gone.
/// Returns whether there are others, and the status of `wanted` if it has ended.
fn reap(wanted: isize, others: &mut Others) -> (bool, Option<i32>) {
    const WNOHANG: i32 = 1;
    let mut result = None;
    loop {
        let mut status = 0;
        match sys::wait4(-1, &raw mut status, WNOHANG, 0) {
            0 => return (true, result),
            pid if pid < 0 => return (false, result),
            pid if pid == wanted => result = Some(status),
            pid => {
                if pid == others.services {
                    others.services = 0;
                }
                if let Some(process) = others.sessions.iter_mut().find(|process| **process == pid) {
                    *process = 0;
                }
            }
        }
    }
}

/// Waits for a program, and meanwhile for the wish to turn the computer off.
fn wait_for(pid: isize, others: &mut Others) -> i32 {
    loop {
        if let (_, Some(status)) = reap(pid, others) {
            return status;
        }
        others.start();
        match u8::try_from(sys::rt_sigtimedwait(&SIGNALS, None)).unwrap_or(0) {
            sys::SIGTERM => shut_down(sys::LINUX_REBOOT_CMD_RESTART, others),
            sys::SIGUSR1 => shut_down(sys::LINUX_REBOOT_CMD_HALT, others),
            sys::SIGUSR2 | sys::SIGPWR => shut_down(sys::LINUX_REBOOT_CMD_POWER_OFF, others),
            _ => {}
        }
    }
}

/// Lets the services end in their order, while everything that they need is still there. What
/// starts them knows how long each may take, so the time here is only for when it hangs. Whoever
/// asks for the end a second time does not want to wait.
fn end_services(others: &mut Others) {
    const LONGEST_MILLIS: u64 = 120_000;
    let services = others.services;
    if services <= 0 || sys::kill(services, sys::SIGTERM) != 0 {
        return;
    }
    let _ = sys::write(1, b"\ninit: ending the services");
    let end = uptime_millis() + LONGEST_MILLIS;
    while others.services == services && reap(0, others).0 && others.services == services {
        let left = end.saturating_sub(uptime_millis());
        let signal = sys::rt_sigtimedwait(&SIGNALS, Some(&millis_to_time(left)));
        let is_child = signal == isize::from(sys::SIGCHLD);
        if left == 0 || signal > 0 && !is_child {
            break;
        }
    }
}

/// Ends all programs, and then the system. They get some time to save what they do.
fn shut_down(command: usize, others: &mut Others) {
    const STEPS: [(u8, u64); 3] = [
        (sys::SIGTERM, 300),
        // Shells only end with this one.
        (sys::SIGHUP, 5000),
        (sys::SIGKILL, 1000),
    ];
    end_services(others);
    let _ = sys::write(1, b"\ninit: ending all programs\n");
    for (signal, millis) in STEPS {
        let _ = sys::kill(-1, signal);
        let _ = sys::kill(-1, sys::SIGCONT);
        if all_end_within(millis) {
            break;
        }
    }
    let _ = sys::reboot(command);
    let _ = sys::write(2, b"init: the kernel did not turn the computer off\n");
}

fn uptime_millis() -> u64 {
    const CLOCK_MONOTONIC: i32 = 1;
    let mut time = sys::Timespec::default();
    let _ = sys::clock_gettime(CLOCK_MONOTONIC, &mut time);
    (time.tv_sec * 1000 + time.tv_nsec / 1_000_000) as u64
}

fn millis_to_time(millis: u64) -> sys::Timespec {
    sys::Timespec {
        tv_sec: (millis / 1000) as i64,
        tv_nsec: (millis % 1000 * 1_000_000) as i64,
    }
}

fn all_end_within(millis: u64) -> bool {
    let end = uptime_millis() + millis;
    loop {
        if !reap(0, &mut Others::new()).0 {
            return true;
        }
        let left = end.saturating_sub(uptime_millis());
        if left == 0 {
            return false;
        }
        let _ = sys::rt_sigtimedwait(&(1 << (sys::SIGCHLD - 1)), Some(&millis_to_time(left)));
    }
}

/// Runs a program in a session of its own on the first terminal, and returns its status.
/// Meanwhile it looks after the other terminals, and ends the processes that nobody else waits
/// for.
fn run_session(command: &[&CStr], others: &mut Others) -> Option<i32> {
    let pid = start_session(command, 1);
    if pid < 0 {
        return None;
    }
    let status = wait_for(pid, others);
    open_console(b"/dev/console");
    Some(sys::exit_code(status))
}

/// Starts a program of at most three words in a session on a terminal, but only once this terminal
/// is in front. The first one does not wait. Returns the process.
fn start_session(command: &[&CStr], number: usize) -> isize {
    const VT_WAITACTIVE: usize = 0x5607;
    let pid = sys::fork();
    if pid < 0 {
        let _ = sys::write(2, b"init: fork failed\n");
        let _ = sys::nanosleep(&sys::Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        });
        return pid;
    }
    if pid == 0 {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, ptr::null_mut(), 8);
        let _ = sys::setsid();
        // This also makes it the terminal of the session.
        open_console(format!("/dev/tty{number}").as_bytes());
        // It belonged to the user before.
        let _ = sys::fchown(0, 0, 0);
        let _ = sys::fchmod(0, 0o600);
        // Programs have to reach the one for requests also when nobody looks at it.
        if number > 1 && number != REQUESTS {
            let _ = sys::ioctl(0, VT_WAITACTIVE, number);
        }
        let path = command[0].as_ptr().cast();
        let mut argv = [ptr::null(); 4];
        for (place, word) in argv.iter_mut().zip(command) {
            *place = word.as_ptr().cast();
        }
        let envp: [*const u8; 3] = [
            c"TERM=xterm-256color".as_ptr().cast(),
            c"COLORTERM=truecolor".as_ptr().cast(),
            ptr::null(),
        ];
        let _ = sys::execve(path, argv.as_ptr(), envp.as_ptr());
        let _ = sys::write(2, b"init: cannot start ");
        let _ = sys::write(2, command[0].to_bytes());
        let _ = sys::write(2, b"\n");
        // It would be tried again at once.
        let _ = sys::nanosleep(&sys::Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        });
        sys::exit(127);
    }
    pid
}

/// Starts the program that takes care of all services (`programs/src/bin/systemctl`).
fn start_services() -> isize {
    const PROGRAM: &CStr = c"/bin/systemctl";
    const LOG: &CStr = c"/run/services.log";
    const WRITE_CREATE_APPEND: i32 = 0o2101;
    if sys::access(PROGRAM.as_ptr().cast(), 1) != 0 {
        return -1;
    }
    let pid = sys::fork();
    if pid != 0 {
        return pid;
    }
    // If it has just failed, it would do so again at once.
    if sys::access(LOG.as_ptr().cast(), 0) == 0 {
        let _ = sys::nanosleep(&sys::Timespec {
            tv_sec: 1,
            tv_nsec: 0,
        });
    }
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, ptr::null_mut(), 8);
    let _ = sys::setsid();
    let input = sys::open(c"/dev/null".as_ptr().cast(), 0, 0) as i32;
    let output = sys::open(LOG.as_ptr().cast(), WRITE_CREATE_APPEND, 0o600) as i32;
    for (file, place) in [(input, 0), (output, 1), (output, 2)] {
        let _ = sys::dup2(file, place);
    }
    let _ = sys::close(input);
    let _ = sys::close(output);
    let argv = [
        PROGRAM.as_ptr().cast(),
        c"--manager".as_ptr().cast(),
        ptr::null(),
    ];
    let _ = sys::execve(
        PROGRAM.as_ptr().cast(),
        argv.as_ptr(),
        [ptr::null()].as_ptr(),
    );
    sys::exit(127);
}

/// Whether the desktop should come first, instead of the terminal. It needs a screen.
fn starts_with_desktop() -> bool {
    let settings = inst::read_file(b"/etc/ristux/system.conf").unwrap_or_default();
    let mut lines = settings.split(|byte| *byte == b'\n');
    let is_wanted = lines.any(|line| {
        let mut parts = line.splitn(2, |byte| *byte == b'=').map(<[u8]>::trim_ascii);
        parts.next() == Some(b"start") && parts.next() == Some(b"desktop")
    });
    is_wanted && sys::access(c"/dev/dri/card0".as_ptr().cast(), 0) == 0
}

/// Shows another terminal.
fn go_to(number: usize) {
    const VT_ACTIVATE: usize = 0x5606;
    let _ = sys::ioctl(0, VT_ACTIVATE, number);
}

/// Offers to install the system or to try it, again and again.
fn run_live(others: &mut Others) -> ! {
    /// What `ristux-setup` returns if the user wants to try the system.
    const TRY: i32 = 10;
    const TRY_DESKTOP: i32 = 11;
    loop {
        let status = run_session(&[c"/bin/ristux-setup"], others);
        if status == Some(TRY_DESKTOP) {
            let _ = run_session(&[c"/bin/seat", c"-f", c"alice"], others);
            continue;
        }
        if status != Some(TRY) && status != Some(0) {
            let _ = sys::write(
                1,
                b"init: the setup ended; log out of this shell to start it again\n",
            );
        }
        // The sample user has no password.
        let _ = run_session(&[c"/bin/login", c"-f", c"alice"], others);
    }
}

/// A place for what programs need only while the system runs, such as their sockets.
fn mount_run() {
    let run = c"/run".as_ptr().cast();
    let _ = sys::mkdir(run, 0o755);
    if sys::mount(c"tmpfs".as_ptr().cast(), run, c"tmpfs".as_ptr().cast()) < 0
        || !inst::chmod(b"/run", 0o755)
    {
        let _ = sys::write(2, b"init: cannot mount /run\n");
    }
}

/// Gives a new system its number, by which programs tell computers apart. It is not in the image.
fn set_number() {
    const PLACE: &[u8] = b"/etc/machine-id";
    if inst::read_file(PLACE).is_some_and(|known| known.len() >= 32) {
        return;
    }
    let mut number = [0; 16];
    if sys::getrandom(&mut number, 0) != 16 {
        return;
    }
    // As a random UUID, of which it has the form.
    number[6] = number[6] & 0x0f | 0x40;
    number[8] = number[8] & 0x3f | 0x80;
    let digit = |half: u8| b"0123456789abcdef"[usize::from(half)];
    let digits = number
        .iter()
        .flat_map(|it| [digit(it >> 4), digit(it & 15)]);
    let text: Vec<u8> = digits.chain([b'\n']).collect();
    if !inst::write_file(PLACE, &text, 0o444) {
        let _ = sys::write(2, b"init: /etc/machine-id cannot be written\n");
    }
}

/// Tells the kernel what makes the own addresses with IPv6: always the same in one network, but
/// different in each, and nobody can guess them. A new system makes it first.
fn set_network_secret() {
    const PLACE: &[u8] = b"/var/lib/network/secret";
    const SET_SECRET: usize = 0x89f3;
    const AF_INET: i32 = 2;
    const DATAGRAMS: i32 = 2;
    let known = inst::read_file(PLACE).and_then(|known| <[u8; 32]>::try_from(known).ok());
    let mut secret = known.unwrap_or_default();
    if known.is_none() {
        if sys::getrandom(&mut secret, 0) != 32 {
            return;
        }
        let _ = sys::mkdir(c"/var/lib/network".as_ptr().cast(), 0o755);
        if !inst::write_file(PLACE, &secret, 0o600) {
            let _ = sys::write(2, b"init: /var/lib/network/secret cannot be written\n");
        }
    }
    let socket = sys::socket(AF_INET, DATAGRAMS, 0) as i32;
    let _ = sys::ioctl(socket, SET_SECRET, secret.as_ptr() as usize);
    let _ = sys::close(socket);
}

/// Turns the firewall on, and gives network cards the addresses that somebody has chosen. The kernel
/// asks for the others.
fn set_up_network() {
    run(c"/bin/ufw", c"init");
    if sys::access(c"/etc/network/interfaces".as_ptr().cast(), 0) == 0 {
        run(c"/bin/ifup", c"-a");
    }
}

/// Runs a program to its end.
fn run(program: &CStr, argument: &CStr) {
    let pid = sys::fork();
    if pid == 0 {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, ptr::null_mut(), 8);
        let argv = [
            program.as_ptr().cast(),
            argument.as_ptr().cast(),
            ptr::null(),
        ];
        let _ = sys::execve(
            program.as_ptr().cast(),
            argv.as_ptr(),
            [ptr::null()].as_ptr(),
        );
        sys::exit(127);
    }
    let _ = sys::wait4(pid, ptr::null_mut(), 0, 0);
}

/// The version of the system that the boot loader has chosen. It starts
/// `/system/VERSION/bin/init`, or only `/bin/init` if it does not know about versions.
fn chosen_version(program: &[u8]) -> Option<&[u8]> {
    let version = program
        .strip_prefix(b"/system/")?
        .strip_suffix(b"/bin/init")?;
    (!version.contains(&b'/')).then_some(version)
}

/// Lets `pkg` make the chosen version the one that is used, if another one was used before.
/// Nothing runs yet, so nobody sees half of each.
fn go_to_version(version: &[u8]) {
    let program = [b"/system/", version, b"/bin/pkg"].concat();
    let (program, version) = (cstr(&program), cstr(version));
    let pid = sys::fork();
    if pid == 0 {
        let argv = [
            program.as_ptr().cast(),
            c"start".as_ptr().cast(),
            version.as_ptr().cast(),
            ptr::null(),
        ];
        let _ = sys::execve(argv[0], argv.as_ptr(), [ptr::null()].as_ptr());
        sys::exit(127);
    }
    let mut status = 0;
    let _ = sys::wait4(pid, &raw mut status, 0, 0);
    if status != 0 {
        let _ = sys::write(2, b"init: cannot go to the version that was chosen\n");
    }
}

/// Once the system has run for a while, a new version may start from now on. If it does not get
/// this far, the boot loader takes the old one the next time. `docs/updates.md` has more.
///
/// Returns the process that waits, which must not go on if something is wrong.
fn confirm_later() -> Option<i32> {
    const SECONDS: i64 = 30;
    if sys::access(c"/var/lib/pkg/trial".as_ptr().cast(), 0) != 0 {
        return None;
    }
    match sys::fork() {
        0 => {}
        pid => return i32::try_from(pid).ok().filter(|pid| *pid > 0),
    }
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &0, ptr::null_mut(), 8);
    let _ = sys::setsid();
    let _ = sys::nanosleep(&sys::Timespec {
        tv_sec: SECONDS,
        tv_nsec: 0,
    });
    let null = sys::open(c"/dev/null".as_ptr().cast(), 1, 0) as i32;
    let _ = sys::dup2(null, 1);
    let argv = [
        c"/bin/pkg".as_ptr().cast(),
        c"confirm".as_ptr().cast(),
        ptr::null(),
    ];
    let _ = sys::execve(argv[0], argv.as_ptr(), [ptr::null()].as_ptr());
    sys::exit(127);
}

fn main(args: &[&[u8]]) -> i32 {
    let _ = sys::rt_sigprocmask(SIG_SETMASK, &SIGNALS, ptr::null_mut(), 8);
    let version = args.first().and_then(|program| chosen_version(program));
    if let Some(version) = version {
        go_to_version(version);
    }
    mount_run();
    inst::load_console_settings();
    if let Some(name) = inst::read_file(b"/etc/hostname") {
        let name = name.trim_ascii();
        let _ = sys::sethostname(name.as_ptr(), name.len());
    }

    set_number();
    set_network_secret();
    set_up_network();
    let others = &mut Others::new();
    if is_live() {
        run_live(others);
    }

    let mut confirmation = version.and_then(|_| confirm_later());
    let _ = sys::write(1, b"init: spawning /bin/login\n");
    if starts_with_desktop() {
        go_to(DESKTOP);
    }

    loop {
        /// What `start_session` returns if there is no such program, or it cannot run.
        const NOT_STARTED: i32 = 127;
        let status = run_session(&[c"/bin/login"], others);
        if status == Some(NOT_STARTED)
            && let Some(process) = confirmation.take()
        {
            let _ = sys::kill(process as _, sys::SIGKILL);
        }
        let _ = sys::write(1, b"init: /bin/login exited; respawning\n");
    }
}

ristux_userland::program_main!(main);
