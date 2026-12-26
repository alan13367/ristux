//! Says which file a command runs.

use std::{env, os::unix::ffi::OsStrExt, process::ExitCode};

use ristux_programs::{
    args::{self, Known},
    path,
};

const KNOWN: Known = Known {
    short: "ash",
    long: &[("all", 'a'), ("silent", 's'), ("help", 'h')],
    stops_early: false,
};

fn can_run(name: &[u8]) -> bool {
    let Ok(name) = std::ffi::CString::new(name) else {
        return false;
    };
    path(name.as_bytes()).is_file()
        // SAFETY: The name ends with a zero byte.
        && unsafe { libc::access(name.as_ptr(), libc::X_OK) } == 0
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprintln!("which: {message}\nUsage: which [-as] NAME...");
            return ExitCode::from(2);
        }
    };
    let has = |wanted: char| found.options.iter().any(|(letter, _)| *letter == wanted);
    if has('h') {
        println!(
            "Usage: which [-as] NAME...\nShow which files the commands NAME run.\n\n  -a, --all     show all that PATH leads to\n  -s, --silent  show nothing, only set the exit status"
        );
        return ExitCode::SUCCESS;
    }
    let search = env::var_os("PATH").unwrap_or_default();
    let mut is_fine = !found.rest.is_empty();
    for name in &found.rest {
        let candidates: Vec<Vec<u8>> = match name.contains(&b'/') {
            true => vec![name.clone()],
            false => {
                let directories = search.as_bytes().split(|byte| *byte == b':');
                directories
                    .map(|directory| {
                        [
                            if directory.is_empty() {
                                b"."
                            } else {
                                directory
                            },
                            b"/",
                            name,
                        ]
                        .concat()
                    })
                    .collect()
            }
        };
        let files = candidates
            .iter()
            .filter(|file| can_run(file))
            .take(if has('a') { usize::MAX } else { 1 });
        let mut is_known = false;
        for file in files {
            is_known = true;
            if !has('s') {
                println!("{}", String::from_utf8_lossy(file));
            }
        }
        is_fine &= is_known;
    }
    if is_fine {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
