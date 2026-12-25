//! Reminds people of updates. A shell shows `/run/updates` at a login, and the panel of the desktop
//! shows it as a message.

use std::{
    fs, io,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use ristux_programs::describe;

use super::{
    Result, news,
    server::{self, Offer},
    store, system,
};

const PLACE: &str = "/run/updates";
/// Programs for Linux are here, if there are any.
const LINUX: &str = "/var/lib/linux/default";
/// The network has to be there first, and others have more to do right after the start.
const FIRST: Duration = Duration::from_secs(2 * 60);
const USUAL: Duration = Duration::from_secs(24 * 3600);
const AFTER_PROBLEM: Duration = Duration::from_secs(3600);

/// Such as "3 packages for Linux are old, also firefox-esr."
fn about_linux(names: &[&str]) -> Option<String> {
    /// People see these, while all others only help them.
    const KNOWN: [&str; 3] = ["firefox-esr", "firefox", "chromium"];
    let named = KNOWN.iter().find(|name| names.contains(name));
    let also = named.map_or(String::new(), |name| format!(", also {name}"));
    let are = if names.len() == 1 {
        "package for Linux is"
    } else {
        "packages for Linux are"
    };
    (!names.is_empty()).then(|| {
        format!(
            "{} {are} not the newest{also}. 'sudo linux upgrade' gets new ones.",
            names.len()
        )
    })
}

pub fn check() -> Result<()> {
    let mut lines = Vec::new();
    let mut problem = None;
    if server::has_address() {
        match Offer::get().and_then(|offer| Ok(news(&system()?, &offer))) {
            Ok((text, true)) => lines.push(text),
            Ok(_) => {}
            Err(err) => problem = Some(err),
        }
    }
    if fs::exists(LINUX).unwrap_or(false) {
        let output = Command::new("/bin/linux")
            .arg("outdated")
            .stdin(Stdio::null())
            .output();
        let output = output.map_err(|err| format!("linux: {}", describe(&err)))?;
        let text = String::from_utf8_lossy(&output.stdout);
        lines.extend(about_linux(&text.lines().collect::<Vec<_>>()));
        if !output.status.success() {
            let text = String::from_utf8_lossy(&output.stderr);
            problem = Some(text.trim().to_owned());
        }
    }
    match lines.is_empty() {
        // Nothing is new only if everybody has answered.
        true if problem.is_none() => match fs::remove_file(PLACE) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(format!("{PLACE}: {}", describe(&err)));
            }
            _ => {}
        },
        true => {}
        false => {
            let text = lines.join("\n") + "\n";
            // The panel shows it again when the file changes.
            if fs::read_to_string(PLACE).is_ok_and(|old| old == text) {
                return problem.map_or(Ok(()), Err);
            }
            print!("{text}");
            store::write_whole(PLACE.as_ref(), text.as_bytes(), 0o644)?;
        }
    }
    problem.map_or(Ok(()), Err)
}

/// Asks once a day, as long as the computer runs.
pub fn watch(check: impl Fn() -> Result<()>) -> Result<()> {
    let line = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    // What is only tried from a stick gets no updates.
    let is_live = line
        .split_whitespace()
        .any(|word| word == "ristux.mode=live");
    let mut pause = FIRST;
    loop {
        thread::sleep(pause);
        pause = USUAL;
        if !is_live && let Err(err) = check() {
            eprintln!("{err}");
            pause = AFTER_PROBLEM;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux() {
        assert_eq!(about_linux(&[]), None);
        let text = about_linux(&["musl", "firefox-esr"]).unwrap();
        assert!(text.starts_with("2 packages for Linux are not the newest, also firefox-esr."));
        assert!(
            about_linux(&["musl"])
                .unwrap()
                .starts_with("1 package for Linux is not the newest. ")
        );
    }
}
