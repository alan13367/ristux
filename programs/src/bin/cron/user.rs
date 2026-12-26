//! `crontab`: shows and changes the table of a user.

use std::{
    env,
    ffi::CString,
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use ristux_programs::{accounts::Account, describe};

use crate::{SOCKET, service, table};

const HELP: &str = "\
usage:\tcrontab [-u user] [-n] file
\tcrontab [ -u user ] [ -i ] { -e | -l | -r }

\t-h\t(displays this help message)

\tfile\t(default operation is replace, per 1003.2)
\t-n\t(dry run: checks the syntax, then bails out)
\t-u user\t(choose the user whose crontab is touched)

\t-e\t(edit user's crontab)
\t-l\t(list user's crontab)
\t-r\t(delete user's crontab)

\t-i\t(prompt before deleting user's crontab)
";

/// What an empty table begins with.
const EMPTY: &str = "\
# Commands that run at certain times. Each line has five fields and a command:
#
# minute (0-59), hour (0-23), day of the month (1-31), month (1-12), day of the week (0-7, or
# sun-sat). '*' fits always, '*/5' every fifth time, and '1-5' or '1,3' are ranges and lists.
#
# What the commands say is in the journal: 'journalctl -u cron'.
#
# This makes a backup at 5:00 on each Monday:
# 0 5 * * 1 tar -czf /var/tmp/home.tar.gz \"$HOME\"
#
# m h dom mon dow command
";

/// Asks the service. Root can do it without one.
fn ask(what: &str, user: &str, text: &str) -> Result<String, String> {
    let request = format!("{what} {user}\n{text}");
    let failed = |err: io::Error| describe(&err);
    let mut stream = match UnixStream::connect(SOCKET) {
        Ok(stream) => stream,
        // SAFETY: This only asks.
        Err(_) if unsafe { libc::getuid() } == 0 => return service::answer(&request, 0),
        Err(_) => {
            return Err("cron is not running. 'sudo systemctl start cron' starts it".into());
        }
    };
    // An answer can come before everything was read.
    let _ = stream.write_all(request.as_bytes());
    let _ = stream.shutdown(Shutdown::Write);
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(failed)?;
    match answer.split_at_checked(1) {
        Some(("0", text)) => Ok(text.to_owned()),
        Some((_, why)) => Err(why.to_owned()),
        None => Err("cron did not answer".into()),
    }
}

/// Whether a table is right. The text says what is wrong, as `crontab` always did.
fn check(text: &str, name: &str) -> Result<(), String> {
    if !text.is_empty() && !text.ends_with('\n') {
        return Err("new crontab file is missing newline before EOF, can't install.".into());
    }
    table::parse(text, false).map(drop).map_err(|(line, why)| {
        format!("\"{name}\":{line}: {why}\nerrors in crontab file, can't install.")
    })
}

fn is_yes(question: &str) -> bool {
    print!("{question} (y/n) ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().read_line(&mut answer);
    answer.trim_start().starts_with(['y', 'Y'])
}

/// A directory that only this user can see. It goes at the end.
struct Place(PathBuf);

impl Place {
    fn new() -> io::Result<Self> {
        let place = env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into());
        let mut name = CString::new(format!("{place}/crontab.XXXXXX"))?.into_bytes_with_nul();
        // SAFETY: The text ends with a zero byte, and is only changed inside.
        if unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        name.pop();
        Ok(Self(String::from_utf8_lossy(&name).into_owned().into()))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn edit(user: &str, name: &str) -> Result<(), String> {
    let (old, is_new) = match ask("list", user, "") {
        Ok(text) => (text, false),
        Err(why) if why.starts_with("no crontab for") => {
            eprintln!("no crontab for {name} - using an empty one");
            (EMPTY.to_owned(), true)
        }
        Err(why) => return Err(why),
    };
    let failed = |err: io::Error| describe(&err);
    let place = Place::new().map_err(failed)?;
    let path = place.0.join("crontab");
    fs::write(&path, &old).map_err(failed)?;
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|name| env::var(name).ok());
    let editor = editor
        .filter(|editor| !editor.is_empty())
        .unwrap_or_else(|| "vi".into());
    loop {
        // It can have options.
        let status = Command::new("/bin/sh")
            .args(["-c", &format!("{editor} \"$1\""), "sh"])
            .arg(&path)
            .status()
            .map_err(failed)?;
        if !status.success() {
            return Err(format!(
                "\"{editor}\" exited with status {}",
                status.code().unwrap_or(1)
            ));
        }
        let new = fs::read_to_string(&path).map_err(failed)?;
        if new == old {
            eprintln!("No modification made");
            return Ok(());
        }
        match check(&new, &path.to_string_lossy()) {
            Ok(()) => {
                ask("put", user, &new)?;
                println!("crontab: installing new crontab");
                return Ok(());
            }
            Err(why) => {
                eprintln!("{why}");
                if !is_yes("Do you want to retry the same edit?") {
                    let what = if is_new {
                        "nothing was installed"
                    } else {
                        "the old one stays"
                    };
                    return Err(format!("edits left out, {what}"));
                }
            }
        }
    }
}

struct Arguments {
    what: Option<char>,
    user: Option<String>,
    asks: bool,
    only_checks: bool,
    file: Option<String>,
}

fn read() -> Result<Arguments, String> {
    let mut found = Arguments {
        what: None,
        user: None,
        asks: false,
        only_checks: false,
        file: None,
    };
    let usage = |why: &str| format!("crontab: usage error: {why}\n{HELP}");
    let mut words = env::args().skip(1);
    while let Some(word) = words.next() {
        if word == "-" || !word.starts_with('-') {
            if found.file.replace(word).is_some() {
                return Err(usage("only one file can be given"));
            }
            continue;
        }
        let mut letters = word[1..].chars();
        while let Some(letter) = letters.next() {
            match letter {
                'e' | 'l' | 'r' if found.what.is_some() => {
                    return Err(usage("only one operation permitted"));
                }
                'e' | 'l' | 'r' => found.what = Some(letter),
                'i' => found.asks = true,
                'n' | 'T' => found.only_checks = true,
                'u' => {
                    let rest: String = letters.by_ref().collect();
                    let name = if rest.is_empty() {
                        words.next()
                    } else {
                        Some(rest)
                    };
                    found.user = Some(name.ok_or_else(|| usage("-u needs a user"))?);
                }
                'h' => return Err(HELP.into()),
                _ => {
                    eprintln!("crontab: invalid option -- '{letter}'");
                    return Err(usage("unrecognized option"));
                }
            }
        }
    }
    if found.what.is_some() && found.file.is_some() {
        return Err(usage("no arguments permitted after this option"));
    }
    Ok(found)
}

fn run() -> Result<(), String> {
    let arguments = read()?;
    // SAFETY: This only asks.
    let own = Account::by_id(unsafe { libc::getuid() }).map(|account| account.name);
    let user = arguments.user.as_deref().unwrap_or("");
    let name = arguments.user.clone().or(own).unwrap_or_default();
    match arguments.what {
        Some('l') => print!("{}", ask("list", user, "")?),
        Some('r') => {
            if arguments.asks && !is_yes(&format!("crontab: really delete {name}'s crontab?")) {
                return Ok(());
            }
            ask("remove", user, "")?;
        }
        Some(_) => edit(user, &name)?,
        None => {
            let file = arguments.file.as_deref().unwrap_or("-");
            let mut text = Vec::new();
            let result = match file {
                "-" => io::stdin().take(service::LONGEST).read_to_end(&mut text),
                file => fs::read(file).map(|bytes| {
                    text = bytes;
                    text.len()
                }),
            };
            result.map_err(|err| format!("{file}: {}", describe(&err)))?;
            let text = String::from_utf8(text).map_err(|_| "the table is not in UTF-8")?;
            let shown = Path::new(file).file_name().unwrap_or_default();
            check(&text, &shown.to_string_lossy())?;
            if !arguments.only_checks {
                ask("put", user, &text)?;
            }
        }
    }
    Ok(())
}

pub fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let Err(why) = run() else {
        return ExitCode::SUCCESS;
    };
    // Some messages have always been without the name of the command.
    let is_plain = [
        "no crontab for",
        "new crontab file",
        "\"",
        "must be",
        "usage",
        "crontab: ",
    ];
    let has_name =
        !is_plain.iter().any(|start| why.starts_with(start)) || why.contains("exited with");
    let name = if has_name { "crontab: " } else { "" };
    eprint!("{name}{why}{}", if why.ends_with('\n') { "" } else { "\n" });
    ExitCode::FAILURE
}
