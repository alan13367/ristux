//! Shows why programs crashed, with the names of the functions.

use std::{collections::HashMap, fs, process::ExitCode};

use ristux_programs::{
    args::{self, Known},
    dates, describe, end_with_reader,
    symbols::Symbols,
};

const KNOWN: Known = Known {
    short: "arh",
    long: &[("all", 'a'), ("registers", 'r'), ("help", 'h')],
    stops_early: false,
};

const HELP: &str = "\
Usage: crashes [OPTION]... [PID]...
Show why the last program crashed, and in which function. With a PID, show that one.

  -a, --all            show the last 16, the newest at the end
  -r, --registers      with the registers
  -h, --help           show this help

The lines after 'in' are functions that were probably called on the way there. A program
that was built with 'strip' has no names.
";

const PLACE: &str = "/proc/crashes";

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(is_found) => ExitCode::from(u8::from(!is_found)),
        Err(err) => {
            eprintln!("crashes: {err}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool, String> {
    let found = KNOWN.parse(args::all())?;
    let (mut shows_all, mut shows_registers) = (false, false);
    for (letter, _) in found.options {
        match letter {
            'a' => shows_all = true,
            'r' => shows_registers = true,
            _ => {
                print!("{HELP}");
                return Ok(true);
            }
        }
    }
    let wanted: Vec<_> = found
        .rest
        .iter()
        .map(|pid| String::from_utf8_lossy(pid))
        .collect();
    let text = fs::read_to_string(PLACE).map_err(|err| format!("{PLACE}: {}", describe(&err)))?;
    let all = text.split("\n\n").filter(|crash| !crash.is_empty());
    let is_wanted = |crash: &&str| {
        let pid = crash.lines().find_map(|line| line.strip_prefix("pid: "));
        wanted.is_empty() || pid.is_some_and(|pid| wanted.iter().any(|other| other == pid))
    };
    let mut shown: Vec<_> = all.filter(is_wanted).collect();
    if wanted.is_empty() && !shows_all {
        shown = shown.pop().into_iter().collect();
    }
    let mut programs = HashMap::new();
    for (index, crash) in shown.iter().enumerate() {
        if index > 0 {
            println!();
        }
        print!("{}", explain(crash, shows_registers, &mut programs));
    }
    if shown.is_empty() {
        eprintln!("crashes: no program has crashed");
    }
    Ok(!shown.is_empty())
}

fn explain(crash: &str, shows_registers: bool, programs: &mut HashMap<String, Symbols>) -> String {
    let fields: Vec<_> = crash
        .lines()
        .filter_map(|line| line.split_once(": "))
        .collect();
    let field = |name: &str| {
        let found = fields.iter().find(|(other, _)| *other == name);
        found.map_or("", |(_, value)| *value)
    };
    let time = field("time").parse().unwrap_or(0);
    let mut text = format!(
        "{} (process {}) at {}\n  {}\n",
        field("crash"),
        field("pid"),
        moment(time),
        match field("call") {
            "" => reason(field("signal"), field("address")),
            call => format!("SIGSYS: it made system call {call}, which its filter forbids"),
        },
    );
    let mut last = String::new();
    for (name, value) in &fields {
        let (word, is_caller) = match *name {
            "at" => ("in  ", false),
            "from" => ("from", true),
            _ => continue,
        };
        let (addr, file) = value.split_once(' ').unwrap_or((value, ""));
        let number = u64::from_str_radix(addr.trim_start_matches("0x"), 16).unwrap_or(0);
        let symbols = programs
            .entry(file.to_owned())
            .or_insert_with(|| Symbols::read(file).unwrap_or_default());
        // A call can be the last instruction of its function.
        let found = symbols.find(number - u64::from(is_caller && number > 0));
        let place = match found {
            Some((name, distance)) => format!("{name} + {distance:#x}"),
            None => format!("{addr} {file}"),
        };
        // The same function many times is one that calls itself.
        let line = format!("  {word} {}\n", place.trim_end());
        if line != last {
            text += &line;
        }
        last = line;
    }
    if shows_registers {
        let is_register = |name: &str| name.starts_with('r') && name != "reason";
        let registers: Vec<_> = fields
            .iter()
            .filter(|(name, _)| is_register(name))
            .map(|(name, value)| format!("{name:6} {value:18}"))
            .collect();
        for row in registers.chunks(3) {
            text += &format!("  {}\n", row.join("  ").trim_end());
        }
    }
    text
}

fn moment(time: i64) -> String {
    let text = dates::format(b"%Y-%m-%d %H:%M:%S", time, &dates::parts(time, false));
    String::from_utf8_lossy(&text).into_owned()
}

fn reason(signal: &str, addr: &str) -> String {
    let number = u64::from_str_radix(addr.trim_start_matches("0x"), 16).unwrap_or(0);
    let what = match signal {
        "SIGSEGV" if number < 4096 => "used a null pointer",
        "SIGSEGV" => "used memory that it does not have, or may not use so",
        "SIGABRT" => "ended itself, for example after a panic",
        "SIGILL" => "ran an instruction that does not exist, which Rust uses to end at once",
        "SIGFPE" => "divided by zero, or a result was too big",
        "SIGBUS" => "used a part of a file that is no longer there",
        "SIGTRAP" => "ran into a breakpoint",
        _ => "crashed",
    };
    match addr {
        "" => format!("{signal}: it {what}"),
        _ => format!("{signal}: it {what}, at {addr}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains() {
        let crash = "crash: /none/x\npid: 7\nuser: 0\ntime: 0\nsignal: SIGSEGV\naddress: 0x8\n\
                     rip: 0x401000\nrsp: 0x7000\nat: 0x401000 /none/x\nfrom: 0x402000 /none/x";
        let text = explain(crash, true, &mut HashMap::new());
        let expected = "  SIGSEGV: it used a null pointer, at 0x8\n  in   0x401000 /none/x\n  \
                        from 0x402000 /none/x\n  rip    0x401000            rsp    0x7000\n";
        assert!(text.starts_with("/none/x (process 7) at "), "{text}");
        assert!(text.ends_with(expected), "{text}");
    }
}
