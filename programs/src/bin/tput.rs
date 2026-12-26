//! Writes what controls the terminal. Also `clear` and `reset`, by their names.
//!
//! All terminals of today understand the same sequences, so there is no table of terminals.
//! Only `dumb`, which programs choose when nobody looks at the output, understands none.

use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    process::ExitCode,
};

const HELP: &str = "\
Usage: tput [-T TERMINAL] [-S] NAME [NUMBER]...
Write what makes the terminal do something, or show what it can do. -S reads
the names from the standard input.

  cols, lines, colors       show how large it is, and how many colors it has
  bold, dim, smul, rmul, rev, smso, rmso, sitm, ritm, blink, invis, sgr0
                            the look of what follows; sgr0 ends all of it
  setaf N, setab N, op      the color of the text, of the ground, the usual ones
  clear, ed, el, el1        clear everything, all after the cursor, the line
  cup LINE COLUMN, home, cuu N, cud N, cuf N, cub N, sc, rc
                            move the cursor, keep its place, go back to it
  civis, cnorm              hide and show the cursor
  smcup, rmcup              use another screen, and go back
  bel, cr, reset, init      ring, go to the start of the line, start over
";

const DUMB: &str = "dumb";
const RESET: &str = "\x1bc\x1b[!p\x1b[?3;4l\x1b[4l\x1b>";

fn size() -> (u16, u16) {
    for file in [2, 1, 0] {
        // SAFETY: The structure has room for the answer.
        let (result, size) = unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            (libc::ioctl(file, libc::TIOCGWINSZ, &mut size), size)
        };
        if result == 0 && size.ws_col > 0 {
            return (size.ws_col, size.ws_row);
        }
    }
    let number = |name: &str| env::var(name).ok().and_then(|text| text.parse().ok());
    (
        number("COLUMNS").unwrap_or(80),
        number("LINES").unwrap_or(24),
    )
}

/// The text for a name, or nothing if it has no meaning.
fn sequence(name: &str, numbers: &[u32], terminal: &str) -> Option<String> {
    let first = numbers.first().copied().unwrap_or(0);
    let second = numbers.get(1).copied().unwrap_or(0);
    let has_many = terminal.contains("256") || env::var("COLORTERM").is_ok();
    let color = |normal: u32, bright: u32| match first {
        0..8 => format!("\x1b[{}m", normal + first),
        8..16 => format!("\x1b[{}m", bright + first - 8),
        _ => format!("\x1b[{};5;{first}m", normal + 8),
    };
    Some(match name {
        "cols" => format!("{}\n", size().0),
        "lines" => format!("{}\n", size().1),
        "colors" if terminal == DUMB => "-1\n".into(),
        "colors" => format!("{}\n", if has_many { 256 } else { 8 }),
        "bold" | "smbold" => "\x1b[1m".into(),
        "dim" => "\x1b[2m".into(),
        "sitm" => "\x1b[3m".into(),
        "ritm" => "\x1b[23m".into(),
        "smul" => "\x1b[4m".into(),
        "rmul" => "\x1b[24m".into(),
        "blink" => "\x1b[5m".into(),
        "rev" | "smso" => "\x1b[7m".into(),
        "rmso" => "\x1b[27m".into(),
        "invis" => "\x1b[8m".into(),
        "sgr0" | "me" => "\x1b(B\x1b[m".into(),
        "op" => "\x1b[39;49m".into(),
        "setaf" | "setf" => color(30, 90),
        "setab" | "setb" => color(40, 100),
        "clear" => "\x1b[H\x1b[2J\x1b[3J".into(),
        "ed" => "\x1b[J".into(),
        "el" => "\x1b[K".into(),
        "el1" => "\x1b[1K".into(),
        "cup" => format!("\x1b[{};{}H", first + 1, second + 1),
        "home" => "\x1b[H".into(),
        "hpa" => format!("\x1b[{}G", first + 1),
        "vpa" => format!("\x1b[{}d", first + 1),
        "cuu" => format!("\x1b[{first}A"),
        "cud" => format!("\x1b[{first}B"),
        "cuf" => format!("\x1b[{first}C"),
        "cub" => format!("\x1b[{first}D"),
        "cuu1" => "\x1b[A".into(),
        "cud1" => "\n".into(),
        "cuf1" => "\x1b[C".into(),
        "cub1" => "\x08".into(),
        "il" => format!("\x1b[{first}L"),
        "dl" => format!("\x1b[{first}M"),
        "ich" => format!("\x1b[{first}@"),
        "dch" => format!("\x1b[{first}P"),
        "csr" => format!("\x1b[{};{}r", first + 1, second + 1),
        "sc" => "\x1b7".into(),
        "rc" => "\x1b8".into(),
        "civis" => "\x1b[?25l".into(),
        "cnorm" | "cvvis" => "\x1b[?12l\x1b[?25h".into(),
        "smcup" => "\x1b[?1049h\x1b[22;0;0t".into(),
        "rmcup" => "\x1b[?1049l\x1b[23;0;0t".into(),
        "smkx" => "\x1b[?1h\x1b=".into(),
        "rmkx" => "\x1b[?1l\x1b>".into(),
        "bel" => "\x07".into(),
        "cr" => "\r".into(),
        "init" => "\x1b[!p\x1b[?3;4l\x1b[4l\x1b>".into(),
        "reset" => RESET.into(),
        "longname" => format!("{terminal} terminal"),
        _ => return None,
    })
}

/// Whether even a terminal without any abilities has this one.
fn is_simple(name: &str) -> bool {
    ["cols", "lines", "colors", "bel", "cr", "longname"].contains(&name)
}

fn write(text: &str) -> ExitCode {
    match io::stdout().write_all(text.as_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// Makes a terminal usable again after a program has left it in a strange state.
fn reset() {
    // SAFETY: The structure is valid for both calls.
    unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(2, &mut settings) == 0 {
            settings.c_iflag |= libc::BRKINT | libc::ICRNL | libc::IXON;
            settings.c_iflag &= !(libc::IGNBRK | libc::INLCR | libc::IGNCR | libc::ISTRIP);
            settings.c_oflag |= libc::OPOST | libc::ONLCR;
            settings.c_lflag |= libc::ISIG | libc::ICANON | libc::ECHO | libc::ECHOE | libc::ECHOK;
            settings.c_lflag &= !(libc::ECHONL | libc::NOFLSH);
            libc::tcsetattr(2, libc::TCSADRAIN, &settings);
        }
    }
}

fn main() -> ExitCode {
    ristux_programs::end_with_reader();
    let mut args: Vec<String> = env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let own = args.remove(0);
    let own = own.rsplit('/').next().unwrap_or_default();
    let mut terminal = env::var("TERM").unwrap_or_default();
    if let Some(at) = args.iter().position(|arg| arg.starts_with("-T")) {
        let given = args.remove(at);
        terminal = match &given[2..] {
            "" if at < args.len() => args.remove(at),
            text => text.to_owned(),
        };
    }
    if args
        .first()
        .is_some_and(|arg| arg == "--help" || arg == "-h")
    {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    match own {
        "clear" if terminal.is_empty() => {
            eprintln!("TERM environment variable not set.");
            return ExitCode::FAILURE;
        }
        "clear" if terminal == DUMB => return ExitCode::FAILURE,
        // With -x, what was scrolled away stays.
        "clear" if args.iter().any(|arg| arg == "-x") => return write("\x1b[H\x1b[2J"),
        "clear" => return write("\x1b[H\x1b[2J\x1b[3J"),
        "reset" => {
            reset();
            return write(RESET);
        }
        _ => {}
    }
    if terminal.is_empty() {
        eprintln!("tput: No value for $TERM and no -T specified");
        return ExitCode::from(2);
    }
    let lines: Vec<Vec<String>> = match args.first().map(String::as_str) {
        None => {
            eprintln!("Usage: tput [-T TERMINAL] [-S] NAME [NUMBER]...");
            return ExitCode::from(2);
        }
        Some("-V") => {
            println!("tput (ristux) {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some("-S") => {
            let mut text = String::new();
            let _ = io::stdin().read_to_string(&mut text);
            text.lines()
                .map(|line| line.split_whitespace().map(str::to_owned).collect())
                .collect()
        }
        Some(_) => vec![args],
    };
    let mut text = String::new();
    for line in lines.iter().filter(|line| !line.is_empty()) {
        let mut at = 0;
        while at < line.len() {
            let name = &line[at];
            let numbers: Vec<u32> = line[at + 1..]
                .iter()
                .map_while(|arg| arg.parse().ok())
                .collect();
            at += 1 + numbers.len();
            if name == "reset" && io::stderr().is_terminal() {
                reset();
            }
            if terminal == DUMB && !is_simple(name) && sequence(name, &numbers, DUMB).is_some() {
                let _ = write(&text);
                return ExitCode::FAILURE;
            }
            match sequence(name, &numbers, &terminal) {
                Some(part) => text += &part,
                None => {
                    let _ = write(&text);
                    eprintln!("tput: unknown terminfo capability '{name}'");
                    return ExitCode::from(4);
                }
            }
        }
    }
    write(&text)
}
