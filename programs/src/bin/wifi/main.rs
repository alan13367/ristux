//! `wifi`: shows and joins networks without a cable.

mod keeper;
mod service;

use std::{
    env,
    io::{self, IsTerminal, Write},
    process::ExitCode,
};

use ristux_programs::{describe, end_with_reader, format::width_of, terminal::Keys};
use ristux_wifi::{
    ask::{self, Access, Entry, Refusal, Stage, Status, bars},
    saved::escaped,
    station::Problem,
};

const HELP: &str = "\
Usage: wifi [COMMAND]
Networks without a cable.

  status          show which network is joined (without COMMAND, too)
  list            search, and show the networks that are there
  join NAME       join a network, and remember it; asks for its password
      --hidden    it does not say its name
  leave           leave the network until 'join' or the next start
  forget NAME     do not join it any more, and forget its password
  on, off         turn the radio on or off, also for the next start
  --help          show this help

'join' reads the password from standard input if that is no terminal. Names that have bytes which
are no text are written like 'caf\\xe9'. The status is 1 if something did not work, and 2 for a
wrong command.
";

fn main() -> ExitCode {
    end_with_reader();
    let words: Vec<String> = env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let result = match words[..] {
        [] | ["status"] => show_status(),
        ["list"] => show_list(),
        ["join", name] => join(name, false),
        ["join", name, "--hidden"] | ["join", "--hidden", name] => join(name, true),
        ["leave"] => finish(ask::leave()),
        ["forget", name] => name_of(name).and_then(|name| finish(ask::forget(&name))),
        ["on"] => finish(ask::turn(true)),
        ["off"] => finish(ask::turn(false)),
        ["serve"] => match service::run() {
            Ok(code) => return code,
            Err(err) => Err(describe(&err)),
        },
        ["keep"] => keeper::run().map_err(|err| describe(&err)),
        ["-h" | "--help"] => {
            print!("{HELP}");
            Ok(())
        }
        ["--version"] => {
            println!("wifi (ristux) {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("wifi: this command does not exist\nTry 'wifi --help' for more information.");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("wifi: {problem}");
            ExitCode::FAILURE
        }
    }
}

/// The service does not answer.
fn no_service(err: &io::Error) -> String {
    if !ask::is_there() {
        return "this computer has no radio that Ristux knows".to_owned();
    }
    match err.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            "the service does not run; try 'systemctl start wifi'".to_owned()
        }
        _ => describe(err),
    }
}

fn finish(result: io::Result<Result<(), Refusal>>) -> Result<(), String> {
    let result = result.map_err(|err| no_service(&err))?;
    result.map_err(|refusal| text_of(&refusal))
}

fn text_of(refusal: &Refusal) -> String {
    let text = match refusal {
        Refusal::NotAllowed => "only root and people at the computer can do this",
        Refusal::BadPassword => "a password has 8 to 63 letters without accents",
        Refusal::NoRadio => "the radio is off or does not work; see 'wifi status'",
        Refusal::Unknown => "the service does not understand it",
        Refusal::Problem(problem) => match problem {
            Problem::NotFound => "there is no such network",
            Problem::WrongPassword => "the password is wrong",
            Problem::NeedsPassword => "the network wants a password",
            Problem::NotSupported => "the network wants something that Ristux cannot do yet",
            Problem::NoAnswer => "the network does not answer",
            Problem::Suspicious => "the network is not protected as it should be",
            Problem::Lost => "somebody else has changed the network",
            Problem::Refused(reason) => return format!("the network refuses (reason {reason})"),
        },
    };
    text.to_owned()
}

fn name_of(text: &str) -> Result<Vec<u8>, String> {
    let name = ristux_wifi::saved::unescaped(text);
    // A single `\` is most likely just a letter of the name.
    let name = name.or_else(|| Some(text.as_bytes().to_vec()).filter(|it| it.len() <= 32));
    let name = name.filter(|name| !name.is_empty());
    name.ok_or("a name has 1 to 32 bytes".to_owned())
}

fn show_status() -> Result<(), String> {
    let status = ask::status().map_err(|err| no_service(&err))?;
    let name = escaped(&status.name);
    match status.stage {
        Stage::Off => println!("The radio is off."),
        Stage::Broken => println!("The radio does not work: {}.", status.problem),
        Stage::Free => println!("No network is joined."),
        Stage::Joining => println!("Joining {name}"),
        Stage::Joined => {
            let Status {
                signal, channel, ..
            } = status;
            println!("Joined {name} (channel {channel}, {signal} dBm)");
        }
    }
    Ok(())
}

fn show_list() -> Result<(), String> {
    let list = ask::list(true).map_err(|err| no_service(&err))?;
    if list.is_empty() {
        let status = ask::status().map_err(|err| no_service(&err))?;
        if matches!(status.stage, Stage::Off | Stage::Broken) {
            return show_status();
        }
        println!("There are no networks.");
        return Ok(());
    }
    print!("{}", table(&list));
    Ok(())
}

fn table(list: &[Entry]) -> String {
    let names: Vec<String> = list.iter().map(|entry| escaped(&entry.name)).collect();
    let width = names.iter().map(|name| width_of(name)).max().unwrap_or(0).max(4);
    let pad = |name: &str| " ".repeat(width.saturating_sub(width_of(name)));
    let mut text = format!("  NAME{}  SIGNAL         CHANNEL  ACCESS\n", pad("NAME"));
    for (entry, name) in list.iter().zip(&names) {
        let mark = if entry.is_joined { '*' } else { ' ' };
        let strength = usize::from(bars(entry.signal));
        let bars = "#".repeat(strength) + &".".repeat(4 - strength);
        let access = match (entry.access, entry.is_known) {
            (Access::Unsupported, _) => "not supported",
            (_, true) => "known",
            (Access::Open, false) => "open",
            (Access::Password, false) => "password",
        };
        let (signal, channel) = (entry.signal, entry.channel);
        let pad = pad(name);
        text += &format!("{mark} {name}{pad}  {bars} {signal:>4} dBm  {channel:>7}  {access}\n");
    }
    text
}

/// Reads a line without showing it.
fn read_password() -> Result<String, String> {
    let read_line = || {
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(|err| describe(&err))?;
        Ok(line.trim_end_matches(['\n', '\r']).to_owned())
    };
    if !io::stdin().is_terminal() {
        return read_line();
    }
    const CONTROL_C: u8 = 3;
    const CONTROL_D: u8 = 4;
    const BACKSPACE: [u8; 2] = [8, 127];
    eprint!("Password: ");
    let _ = io::stderr().flush();
    let keys = Keys::new().map_err(|err| describe(&err))?;
    let mut password = Vec::new();
    loop {
        match keys.next(u64::MAX) {
            Some(b'\n' | b'\r') => break,
            None | Some(CONTROL_C | CONTROL_D) => {
                eprintln!();
                return Err("nothing was changed".to_owned());
            }
            Some(byte) if BACKSPACE.contains(&byte) => {
                password.pop();
            }
            Some(byte) => password.push(byte),
        }
    }
    eprintln!();
    String::from_utf8(password).map_err(|_| text_of(&Refusal::BadPassword))
}

fn join(name: &str, is_hidden: bool) -> Result<(), String> {
    let name = name_of(name)?;
    let list = ask::list(false).map_err(|err| no_service(&err))?;
    let mut entry = list.into_iter().find(|entry| entry.name == name);
    if entry.is_none() && !is_hidden {
        let list = ask::list(true).map_err(|err| no_service(&err))?;
        entry = list.into_iter().find(|entry| entry.name == name);
    }
    let password = match &entry {
        Some(entry) if entry.is_known || entry.access == Access::Open => String::new(),
        None if !is_hidden => return Err(text_of(&Refusal::Problem(Problem::NotFound))),
        _ => read_password()?,
    };
    match ask::join(&name, &password, is_hidden).map_err(|err| no_service(&err))? {
        Ok(()) => {
            println!("Joined {}", escaped(&name));
            Ok(())
        }
        // The password that is known may be an old one.
        Err(Refusal::Problem(Problem::WrongPassword)) if password.is_empty() => {
            eprintln!("wifi: the password that was known is wrong now");
            let password = read_password()?;
            finish(ask::join(&name, &password, is_hidden))
        }
        Err(refusal) => Err(text_of(&refusal)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_have_straight_columns() {
        let entry = |name: &str, signal, access, is_known, is_joined| Entry {
            name: name.into(),
            signal,
            channel: 6,
            access,
            is_known,
            is_joined,
        };
        let text = table(&[
            entry("home", -40, Access::Password, true, true),
            entry("café über", -90, Access::Open, false, false),
        ]);
        let expected = "  NAME       SIGNAL         CHANNEL  ACCESS\n\
                        * home       ####  -40 dBm        6  known\n  \
                        café über  ....  -90 dBm        6  open\n";
        assert_eq!(text, expected);
    }

    #[test]
    fn names_are_read_as_they_are_shown() {
        assert_eq!(name_of("caf\\xe9").unwrap(), b"caf\xe9");
        assert_eq!(name_of("a\\b").unwrap(), b"a\\b");
        assert!(name_of("").is_err() && name_of(&"x".repeat(33)).is_err());
    }
}
