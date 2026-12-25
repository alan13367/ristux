//! What the programs have in common that check the kernel.

use alloc::{format, string::String};

use crate::sys;

/// After this time without a new result, a program counts as stuck, in milliseconds.
const PATIENCE: i32 = 20_000;

/// Counts what is right and what is not.
pub struct Checks {
    program: &'static str,
    /// Where the files are that are checked now, for the names of the checks.
    pub place: &'static str,
    /// Where the watcher of the program learns which check has ended.
    progress: i32,
    is_verbose: bool,
    passed: usize,
    failed: usize,
}

impl Checks {
    pub fn new(program: &'static str, is_verbose: bool) -> Self {
        Self {
            program,
            place: "",
            progress: watch(program),
            is_verbose,
            passed: 0,
            failed: 0,
        }
    }

    /// Prints the result, and returns the status of the program.
    pub fn finish(&self) -> i32 {
        let Self {
            program,
            passed,
            failed,
            ..
        } = self;
        print(&format!("{program}: {passed} passed, {failed} failed\n"));
        self.finish_part()
    }

    /// Returns the status of a process that did some of the checks for another one.
    pub fn finish_part(&self) -> i32 {
        let _ = sys::write(self.progress, b"\n");
        i32::from(self.failed > 0)
    }

    /// Runs some of the checks in a process of their own.
    pub fn in_child(&mut self, name: &str, run: impl FnOnce(&mut Self)) {
        let results = pipe();
        let pid = sys::fork();
        if pid == 0 {
            (self.passed, self.failed) = (0, 0);
            run(self);
            let counts = [self.passed as u32, self.failed as u32].map(u32::to_le_bytes);
            let _ = sys::write(results[1], counts.as_flattened());
            sys::exit_group(0);
        }
        let _ = sys::close(results[1]);
        let mut counts = [0; 8];
        let is_complete = sys::read(results[0], &mut counts) == counts.len() as isize;
        let _ = sys::close(results[0]);
        let _ = wait(pid, 0);
        let count = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|byte| counts[at + byte]));
        self.passed += count(0) as usize;
        self.failed += count(4) as usize;
        self.that(&format!("{name}: all checks ran"), is_complete);
    }

    pub fn that(&mut self, name: &str, ok: bool) {
        let name = match self.place {
            "" => String::from(name),
            place => format!("{place}: {name}"),
        };
        let _ = sys::write(self.progress, format!("{name}\n").as_bytes());
        if ok {
            self.passed += 1;
            if self.is_verbose {
                print(&format!("{}: ok: {name}\n", self.program));
            }
        } else {
            self.failed += 1;
            print(&format!("{}: FAILED: {name}\n", self.program));
        }
    }

    pub fn is(&mut self, name: &str, found: isize, expected: isize) {
        self.that(
            &format!("{name} ({found} instead of {expected})"),
            found == expected,
        );
    }

    /// Checks a time, which may be later than expected by some ticks of the clock.
    pub fn takes(&mut self, name: &str, millis: u64, expected: u64) {
        self.that(
            &format!("{name} (took {millis} instead of {expected} ms)"),
            (expected..expected + 60).contains(&millis),
        );
    }
}

pub fn print(text: &str) {
    let _ = sys::write(1, text.as_bytes());
}

pub fn micros() -> u64 {
    let mut now = sys::Timespec::default();
    let _ = sys::clock_gettime(1, &mut now);
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000
}

pub fn millis() -> u64 {
    micros() / 1000
}

pub fn duration(millis: u64) -> sys::Timespec {
    sys::Timespec {
        tv_sec: (millis / 1000) as i64,
        tv_nsec: (millis % 1000 * 1_000_000) as i64,
    }
}

pub fn sleep(millis: u64) -> isize {
    sys::nanosleep(&duration(millis))
}

/// Runs a function in a new process, which exits with its result.
pub fn spawn(f: impl FnOnce() -> i32) -> isize {
    let pid = sys::fork();
    if pid == 0 {
        sys::exit_group(f());
    }
    pid
}

/// Waits for a process, and returns its status or an error.
pub fn wait(pid: isize, options: i32) -> (isize, i32) {
    let mut status = -1;
    let found = sys::wait4(pid, &mut status, options, 0);
    (found, status)
}

pub fn status_of(f: impl FnOnce() -> i32) -> i32 {
    wait(spawn(f), 0).1
}

pub const fn exited(code: i32) -> i32 {
    code << 8
}

pub fn pipe() -> [i32; 2] {
    let mut ends = [-1; 2];
    let _ = sys::pipe(ends.as_mut_ptr());
    ends
}

pub fn close(ends: [i32; 2]) {
    for end in ends {
        let _ = sys::close(end);
    }
}

/// Starts a process that says after which check this program got stuck, and ends it.
/// Returns where to write the name of each check. An empty one means the end.
fn watch(program: &str) -> i32 {
    const CLOSE_ON_EXEC: i32 = 0o2000000;
    const SIGKILL: u8 = 9;
    let mut ends = [-1; 2];
    let _ = sys::pipe2(ends.as_mut_ptr(), CLOSE_ON_EXEC);
    let [output, input] = ends;
    let watched = sys::getpid();
    // It must not be a child of the program, which counts its children.
    let middle = spawn(|| {
        let _ = spawn(|| {
            let _ = sys::setsid();
            let _ = sys::close(input);
            watch_until_end(program, output, || {
                let _ = sys::kill(watched, SIGKILL);
            });
            0
        });
        0
    });
    let _ = wait(middle, 0);
    let _ = sys::close(output);
    // Out of the way of checks that expect certain numbers.
    const DUPLICATE_CLOSE_ON_EXEC: i32 = 1030;
    let high = sys::fcntl(input, DUPLICATE_CLOSE_ON_EXEC, 900) as i32;
    let _ = sys::close(input);
    high
}

fn watch_until_end(program: &str, output: i32, end: impl Fn()) {
    let mut last = String::new();
    let mut buffer = [0; 4096];
    loop {
        let mut poll = sys::PollFd {
            fd: output,
            events: 1,
            revents: 0,
        };
        if sys::poll(&mut poll, 1, PATIENCE) == 0 {
            print(&format!("{program}: FAILED: stuck after: {last}\n"));
            end();
            return;
        }
        let len = sys::read(output, &mut buffer);
        let Ok(len @ 1..) = usize::try_from(len) else {
            return;
        };
        let text = String::from_utf8_lossy(&buffer[..len]);
        for name in text.lines() {
            if name.is_empty() {
                return;
            }
            last.clear();
            last.push_str(name);
        }
    }
}

/// Memory of the computer in KiB that programs could still get.
pub fn free_memory() -> usize {
    memory_info("MemAvailable:")
}

/// A number in KiB from `/proc/meminfo`.
pub fn memory_info(name: &str) -> usize {
    let fd = sys::open(c"/proc/meminfo".as_ptr().cast(), 0, 0) as i32;
    let mut data = [0; 1024];
    let len = sys::read(fd, &mut data).max(0) as usize;
    let _ = sys::close(fd);
    let text = core::str::from_utf8(&data[..len]).unwrap_or_default();
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.split_whitespace().next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// The numbers and names in the table of system calls in the documentation.
pub fn documented_calls() -> impl Iterator<Item = (usize, &'static str)> {
    let lines = include_str!("../../docs/abi.md").lines();
    lines.filter_map(|line| {
        let (number, rest) = line.strip_prefix("| ")?.split_once(" | `")?;
        Some((number.parse().ok()?, rest.split('`').next()?))
    })
}
