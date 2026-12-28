//! `request`: asks the person at the computer whether a command may run as root.
//!
//! The question appears on a console of its own, `Ctrl+Alt+F8`. Programs can neither read it nor
//! type there, so an agent can ask, but not answer. The same program is the service, as
//! `request serve`, which `init` starts on that console.

mod changes;
mod screen;
mod service;

use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Found, Known},
    describe,
    frames::receive,
};
use serde_json::{Value, json};

const SOCKET: &str = "/run/requests.sock";
/// The status if the command did not run.
const NOT_RUN: u8 = 125;
/// The most that a command can get as its input. Somebody has to read it.
const MOST_INPUT: usize = 256 << 10;

const KNOWN: Known = Known {
    short: "r:it:lh",
    long: &[
        ("reason=", 'r'),
        ("input", 'i'),
        ("timeout=", 't'),
        ("log", 'l'),
        ("help", 'h'),
    ],
    stops_early: true,
};

const HELP: &str = "\
Usage: request [OPTION]... COMMAND [ARGUMENT]...
  or:  request undo NUMBER
Ask the person at this computer whether COMMAND may run as root, wait for the answer, and run
it. They see the command on a console of its own, with Ctrl+Alt+F8, and type their password.

  -r, --reason=TEXT    say what it is for
  -i, --input          give the command what comes from standard input; it is shown, too
  -t, --timeout=TIME   wait for so many seconds (usually 600)
  -l, --log            show the requests of this user as JSON, one in each line; root sees all
  -h, --help           show this help

The command runs in this directory, outside of any sandbox, with a clean environment and
without a terminal. Its output comes back here, and its status is that of 'request'. The status
is 125 if it did not run, and 127 if there is no such command.

If the command changed files in /etc, they are listed at the end with a number, and 'request
undo NUMBER' puts them back, after the person has agreed. Nothing else can be undone this way.
Programs that already use the new settings may have to be started again.

Example: request -r 'a fixed address' ip address replace 192.168.1.10/24 dev eth0
";

fn connect(head: &Value, input: &[u8]) -> Result<BufReader<UnixStream>, String> {
    let failed = |err: io::Error| format!("the service does not answer: {}", describe(&err));
    let mut stream = UnixStream::connect(SOCKET).map_err(|err| match err.kind() {
        // A sandbox does not show what it does not allow.
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound => {
            "there is nobody to ask here; in a sandbox, that needs 'sandbox run --requests'"
                .to_owned()
        }
        _ => failed(err),
    })?;
    stream
        .write_all(format!("{head}\n").as_bytes())
        .map_err(failed)?;
    stream.write_all(input).map_err(failed)?;
    Ok(BufReader::new(stream))
}

fn run() -> Result<u8, String> {
    let Found { options, rest } = KNOWN.parse(args::all())?;
    let (mut reason, mut has_input, mut seconds) = (String::new(), false, 600);
    for (option, value) in options {
        let text = String::from_utf8_lossy(value.as_deref().unwrap_or_default()).into_owned();
        match option {
            'r' => reason = text,
            'i' => has_input = true,
            't' => {
                let number = text.parse().ok().filter(|seconds| *seconds > 0);
                seconds = number.ok_or_else(|| format!("wrong time '{text}'"))?;
            }
            'l' => return show_log(),
            _ => {
                print!("{HELP}");
                return Ok(0);
            }
        }
    }
    let command: Result<Vec<String>, _> = rest.into_iter().map(String::from_utf8).collect();
    let mut command = command.map_err(|_| "the command is not text")?;
    if command.is_empty() {
        return Err("a command is needed; try --help".into());
    }
    if command == ["serve"] {
        return service::serve().map(|()| 0);
    }
    if command.first().is_some_and(|word| word == "undo") {
        let number = undone(&command).ok_or("'undo' needs the number of a request")?;
        // SAFETY: This takes no pointers.
        if unsafe { libc::geteuid() } == 0 {
            return changes::Changes::load(number)?.undo().map(|()| 0);
        }
        command.insert(0, "request".into());
    }
    let mut input = Vec::new();
    if has_input {
        let mut limited = io::stdin().lock().take(MOST_INPUT as u64 + 1);
        limited
            .read_to_end(&mut input)
            .map_err(|err| describe(&err))?;
        if input.len() > MOST_INPUT {
            return Err(format!("the input is longer than {MOST_INPUT} bytes"));
        }
    }
    let directory = env::current_dir().map_err(|err| describe(&err))?;
    let directory = directory
        .to_str()
        .ok_or("the name of this directory is not text")?;
    let head = json!({
        "command": command,
        "reason": reason,
        "directory": directory,
        "input": has_input.then_some(input.len()),
        "seconds": seconds,
    });
    let mut answers = connect(&head, &input)?;
    loop {
        let (kind, data) = receive(&mut answers)
            .map_err(|_| "the service has ended; the command may have run".to_owned())?;
        let written = match kind {
            b'o' => io::stdout()
                .write_all(&data)
                .and_then(|()| io::stdout().flush()),
            b'e' => io::stderr().write_all(&data),
            b'm' => {
                eprintln!("request: {}", String::from_utf8_lossy(&data));
                Ok(())
            }
            b'x' => return Ok(data.first().copied().unwrap_or(NOT_RUN)),
            _ => Ok(()),
        };
        // The command goes on also if nobody wants to know what it says.
        let _ = written;
    }
}

/// The number in the arguments `undo NUMBER`.
fn undone(args: &[String]) -> Option<u32> {
    match args {
        [undo, number] if undo == "undo" => number.parse().ok(),
        _ => None,
    }
}

fn show_log() -> Result<u8, String> {
    ristux_programs::end_with_reader();
    let answers = connect(&json!({"log": true}), &[])?;
    for line in answers.lines() {
        println!("{}", line.map_err(|err| describe(&err))?);
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("request: {message}");
            ExitCode::from(NOT_RUN)
        }
    }
}
