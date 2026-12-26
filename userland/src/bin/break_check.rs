//! Checks the checks. For each system call, this runs the check programs with a call that
//! says that it worked, but does nothing. One of them has to notice it. This needs a
//! kernel with the feature `broken-calls`; `scripts/break_calls.sh` builds and starts it.
//!
//! `break_check <index> <count>` does each `count`-th call, starting with the one at
//! `index`. `break_check <name>...` does certain ones.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use core::ptr;
use ristux_userland::{
    checks::{self, documented_calls, millis, pipe, print, sleep, spawn, wait},
    installer_support::cstr,
    sys,
};

const BREAK_CALL: usize = 0x6272_6f6b;
const SIGKILL: u8 = 9;
/// Longer than any of the programs takes, in milliseconds.
const PATIENCE: u64 = 120_000;

/// The programs, with those first that notice most calls soon.
const PROGRAMS: [&[&str]; 12] = [
    &["sys_check", "-f"],
    &["filter_check"],
    &["trace_check"],
    &["fs_check"],
    &["perm_check"],
    &["mem_check"],
    &["tty_check"],
    &["ipc_check"],
    &["proc_check"],
    &["sandbox_check"],
    // The rest of it needs a network card.
    &["net_check", "firewall"],
    // An empty disk, which `quick_fixture.sh` adds.
    &["disk_check", "-", "vdb"],
];

fn start(args: &[&str], number: usize, output: [i32; 2]) -> isize {
    spawn(|| {
        let args: Vec<_> = args.iter().map(|text| cstr(text.as_bytes())).collect();
        let ends = [ptr::null()];
        let pointers: Vec<_> = args.iter().map(|text| text.as_ptr()).chain(ends).collect();
        let program = cstr(
            format!(
                "/bin/{}",
                String::from_utf8_lossy(&args[0][..args[0].len() - 1])
            )
            .as_bytes(),
        );
        let _ = sys::setsid();
        for file in [1, 2] {
            let _ = sys::dup2(output[1], file);
        }
        checks::close(output);
        // SAFETY: this call only takes a number.
        let _ = unsafe { sys::syscall6(BREAK_CALL, number, 0, 0, 0, 0, 0) };
        sys::execve(
            program.as_ptr(),
            pointers.as_ptr(),
            pointers[args.len()..].as_ptr(),
        );
        1
    })
}

/// Runs a program with a broken call. Returns the first thing that it noticed.
fn run(args: &[&str], number: usize) -> Option<String> {
    let output = pipe();
    let pid = start(args, number, output);
    let _ = sys::close(output[1]);
    let start = millis();
    let mut text = Vec::new();
    let mut has_ended = false;
    let noticed = loop {
        let mut poll = sys::PollFd {
            fd: output[0],
            events: 1,
            revents: 0,
        };
        let is_readable = sys::poll(&mut poll, 1, 50) > 0;
        let mut part = [0; 4096];
        let len = if is_readable {
            sys::read(output[0], &mut part)
        } else {
            0
        };
        text.extend_from_slice(&part[..len.max(0) as usize]);
        let lines = String::from_utf8_lossy(&text);
        if let Some(line) = lines.lines().find(|line| line.contains("FAILED")) {
            break Some(String::from(line));
        }
        if has_ended && len <= 0 {
            let is_fine = lines.contains(" passed, 0 failed\n");
            break (!is_fine).then(|| String::from("it ended early"));
        }
        if millis() - start > PATIENCE {
            break Some(String::from("it did not end"));
        }
        has_ended = has_ended || wait(pid, 1).0 != 0;
    };
    let _ = sys::close(output[0]);
    end_all_after(pid);
    noticed
}

/// What a program can leave behind when it is stopped, and others then stumble over.
struct Place {
    names: Vec<Vec<String>>,
    mounts: String,
}

impl Place {
    const DIRECTORIES: [&str; 3] = ["/tmp", "/root", "/home"];

    fn now() -> Self {
        Self {
            names: Self::DIRECTORIES.map(names_in).into(),
            mounts: String::from_utf8_lossy(&read("/proc/mounts")).into_owned(),
        }
    }

    /// Removes what is new since then.
    fn restore(&self) {
        let now = Self::now();
        for line in now.mounts.lines().rev() {
            if let Some(place) = line.split(' ').nth(1)
                && !self.mounts.contains(line)
            {
                let _ = sys::umount(cstr(place.as_bytes()).as_ptr());
            }
        }
        let all = Self::DIRECTORIES.iter().zip(&self.names).zip(&now.names);
        for ((directory, old), new) in all {
            for name in new.iter().filter(|name| !old.contains(name)) {
                let path = cstr(format!("{directory}/{name}").as_bytes());
                let args = [
                    c"rm".as_ptr().cast(),
                    c"-rf".as_ptr().cast(),
                    path.as_ptr(),
                    ptr::null(),
                ];
                let remove =
                    || sys::execve(c"/bin/rm".as_ptr().cast(), args.as_ptr(), &args[3]) as i32;
                let _ = wait(spawn(remove), 0);
            }
        }
    }
}

fn read(path: &str) -> Vec<u8> {
    let file = sys::open(cstr(path.as_bytes()).as_ptr(), 0, 0) as i32;
    let mut data = vec![0; 16 * 1024];
    let len = sys::read(file, &mut data).max(0) as usize;
    let _ = sys::close(file);
    data.truncate(len);
    data
}

fn names_in(path: &str) -> Vec<String> {
    let directory = sys::open(cstr(path.as_bytes()).as_ptr(), 0, 0) as i32;
    let mut names = Vec::new();
    let mut data = vec![0u8; 16 * 1024];
    while let len @ 1.. = sys::getdents64(directory, &mut data) {
        let mut rest = &data[..len as usize];
        while rest.len() > 19 {
            let size = usize::from(u16::from_le_bytes([rest[16], rest[17]]));
            let name = rest[19..size].split(|byte| *byte == 0).next();
            names.push(String::from_utf8_lossy(name.unwrap_or_default()).into_owned());
            rest = &rest[size..];
        }
    }
    let _ = sys::close(directory);
    names
}

/// Ends the program and everything that it started. Numbers are not used twice.
fn end_all_after(first: isize) {
    loop {
        let last = spawn(|| 0);
        // Some can start others until they notice it, and `init` must learn of all.
        let is_left = (first..last).fold(false, |is_left, pid| {
            sys::kill(pid, SIGKILL) == 0 || is_left
        });
        while wait(-1, 0).0 > 0 {}
        if !is_left {
            return;
        }
        let _ = sleep(5);
    }
}

fn main(args: &[&[u8]]) -> i32 {
    let args: Vec<_> = args[1..]
        .iter()
        .map(|arg| String::from_utf8_lossy(arg))
        .collect();
    let numbers: Vec<usize> = args.iter().filter_map(|arg| arg.parse().ok()).collect();
    let is_chosen = |index: usize, name: &str| match numbers[..] {
        [first, count] if count > 0 => index % count == first,
        _ => args.iter().any(|arg| arg == name),
    };
    let calls = documented_calls().enumerate();
    let mut missed = 0;
    let mut noticed = 0;

    let place = Place::now();
    // Only what fails twice counts, because times can be wrong on a busy computer.
    let run = |program: &[&str], number: usize| {
        let try_once = || {
            let result = run(program, number);
            place.restore();
            result
        };
        try_once().and_then(|_| try_once())
    };

    // Without a broken call, all must pass. Otherwise the rest would say nothing.
    for program in PROGRAMS {
        if let Some(what) = run(program, usize::MAX) {
            print(&format!(
                "break_check: {} fails anyway: {what}\n",
                program[0]
            ));
            print("break_check: 0 noticed, 0 missed\n");
            return 1;
        }
    }
    for (_, (number, name)) in calls.filter(|(index, (_, name))| is_chosen(*index, name)) {
        let start = millis();
        let result = PROGRAMS
            .iter()
            .find_map(|program| Some((program[0], run(program, number)?)));
        let time = millis() - start;
        match result {
            Some((program, what)) => {
                noticed += 1;
                print(&format!(
                    "break_check: {name}: {time} ms, {program}: {what}\n"
                ));
            }
            None => {
                missed += 1;
                print(&format!(
                    "break_check: {name}: NOT NOTICED after {time} ms\n"
                ));
            }
        }
    }
    print(&format!(
        "break_check: {noticed} noticed, {missed} missed\n"
    ));
    i32::from(missed > 0)
}

ristux_userland::program_main!(main);
