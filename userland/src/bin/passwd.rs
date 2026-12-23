#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String};
use ristux_userland::{
    accounts::{self, Shadow},
    installer_support as support, sys,
};

fn fail(message: &[u8]) -> i32 {
    support::eprint(b"passwd: ");
    support::eprint(message);
    support::eprint(b"\n");
    1
}

/// The date of a day since 1970.
fn date(day: u32) -> String {
    // Counted in years from March, so that the leap day comes last.
    let days = day + 719_468;
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u32::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Name, state, last change and limits, as `passwd -S` prints them on Linux.
fn status(entry: &Shadow) -> String {
    let state = if entry.is_locked() {
        "L"
    } else if entry.hash.is_empty() {
        "NP"
    } else {
        "P"
    };
    let changed = entry.changed.map_or(String::from("never"), date);
    let number = |value: Option<u32>| value.map_or(String::from("-1"), |value| format!("{value}"));
    format!(
        "{} {state} {changed} {} {} {} {}\n",
        String::from_utf8_lossy(&entry.name),
        number(entry.min_days),
        number(entry.max_days),
        number(entry.warn_days),
        number(entry.inactive_days),
    )
}

fn main(args: &[&[u8]]) -> i32 {
    if !accounts::standard_files_open() {
        return 1;
    }
    let Some(caller) = accounts::caller() else {
        return fail(b"unknown user");
    };
    let is_root = sys::getuid() == 0;
    let (option, name) = match args.get(1..).unwrap_or_default() {
        [] => (None, &caller.name[..]),
        [option] if option.starts_with(b"-") => (Some(*option), &caller.name[..]),
        [name] => (None, *name),
        [option, name] if option.starts_with(b"-") => (Some(*option), *name),
        _ => return fail(b"usage: passwd [-S | -l | -u | -d | -e] [NAME]"),
    };
    if !is_root && name != caller.name.as_slice() {
        return fail(b"only root can change the password of another user");
    }
    let Some(mut entry) = Shadow::find(name) else {
        return fail(b"unknown user");
    };
    if option == Some(b"-S") {
        support::print(status(&entry).as_bytes());
        return 0;
    }
    if option.is_some() && !is_root {
        return fail(b"only root can do this");
    }
    let changed = match option {
        None => {
            if !is_root {
                if entry.is_too_new() {
                    return fail(b"the password was changed a short time ago");
                }
                if accounts::authenticate(name).is_none() {
                    return fail(b"authentication failed");
                }
            }
            let password = support::prompt_password(b"New password: ");
            if password.is_empty() {
                return fail(b"the password is empty, nothing changed");
            }
            entry.set_password(&password)
        }
        Some(b"-l") => {
            if !entry.is_locked() {
                entry.hash.insert(0, b'!');
            }
            entry.save()
        }
        Some(b"-u") => {
            if entry.hash.len() < 2 || !entry.hash.starts_with(b"!") {
                return fail(b"there is no locked password");
            }
            entry.hash.remove(0);
            entry.save()
        }
        Some(b"-d") => {
            entry.hash.clear();
            entry.save()
        }
        Some(b"-e") => {
            entry.changed = Some(0);
            entry.save()
        }
        Some(_) => return fail(b"usage: passwd [-S | -l | -u | -d | -e] [NAME]"),
    };
    if !changed {
        return fail(b"cannot write /etc/shadow");
    }
    support::print(b"passwd: password updated\n");
    0
}

ristux_userland::program_main!(main);
