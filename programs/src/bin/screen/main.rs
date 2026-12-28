//! `screen`: sees and uses the desktop for somebody, such as an agent, after the user has allowed it.
//! `screen do` lets a model do a task. See `docs/desktop.md` for the design.

mod agent;
mod desk;

use std::{fs, process::ExitCode};

use desk::Desk;
use ristux_drawing::pictures::to_png;
use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader,
};

const KNOWN: Known = Known {
    short: "b:c:m:s:ph",
    long: &[
        ("button=", 'b'),
        ("count=", 'c'),
        ("model=", 'm'),
        ("steps=", 's'),
        ("picture", 'p'),
        ("help", 'h'),
    ],
    stops_early: false,
};

const HELP: &str = "\
Usage: screen show | windows
       screen picture FILE.png
       screen click [--button=left|right|middle] [--count=N] X Y
       screen move X Y
       screen drag X Y TO_X TO_Y
       screen scroll X Y LINES
       screen type TEXT
       screen key KEYS
       screen activate|close WINDOW
       screen allow look|use
       screen stop
       screen do [--model=MODEL] [--steps=N] [--picture] TASK
See and use the desktop. The user is asked first, sees a frame around the screen meanwhile, and
can stop it at any time with Super+Esc.

  show       say in words what can be seen: each window and panel from the top, and below it
             a line for each thing in it, with X Y WIDTH HEIGHT, its kind, and its text
  windows    list the windows, also hidden ones; the first word after 'window' is its number
  picture    save the screen as a picture
  click      click at a place, also twice (--count=2)
  scroll     turn the wheel, down or with a number below zero up
  type       type a text; \\n is Enter
  key        press keys together, such as 'ctrl+s', 'alt+f4', 'enter', or 'down'
  allow      ask the user now; all other commands do so when they need it
  stop       give back what the user has allowed
  do         let a model of 'models' do the task, step by step. It gets the words of 'show', and
             with --picture also a picture. It ends after 40 steps if --steps does not say more.

  -h, --help show this help

Example: screen click 200 340 && screen type 'Hello\\n'
";

type Result<T> = std::result::Result<T, String>;

fn number(text: &str) -> Result<i32> {
    text.parse().map_err(|_| format!("not a number: '{text}'"))
}

fn run() -> Result<()> {
    // `scroll 10 10 -3` is not an option.
    let is_number = |it: &Vec<u8>| it.len() > 1 && it[0] == b'-' && it[1].is_ascii_digit();
    let mut arguments = args::all();
    if arguments.iter().any(is_number) && !arguments.iter().any(|it| it == b"--") {
        arguments.insert(1.min(arguments.len()), b"--".to_vec());
    }
    // Many know another program of this name, whose arguments all begin with an option.
    let is_other = |it: &Vec<u8>| it[..].starts_with(b"-") && it != b"-h" && it != b"--help";
    if arguments.first().is_some_and(is_other) {
        let hint = "this is for the windows of the desktop; use 'tmux' for terminals that stay";
        return Err(hint.into());
    }
    let found = KNOWN.parse(arguments)?;
    if found.has('h') || (found.rest.is_empty() && found.options.is_empty()) {
        print!("{HELP}");
        return Ok(());
    }
    let words: Vec<String> = found
        .rest
        .iter()
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let option = |letter| found.value(letter).map(String::from_utf8_lossy);
    match &*words {
        ["show"] => print!("{}", Desk::open("look")?.words()?),
        ["windows"] => print!("{}", Desk::open("look")?.text("windows")?),
        ["picture", path] => {
            let picture = Desk::open("look")?.picture()?;
            let png = to_png(&picture, picture.area()).map_err(|err| err.to_string())?;
            fs::write(path, png).map_err(|err| format!("{path}: {}", describe(&err)))?;
        }
        ["click", x, y] => {
            let button = match option('b').as_deref() {
                None | Some("left") => 0,
                Some("right") => 1,
                Some("middle") => 2,
                Some(other) => return Err(format!("no such button: '{other}'")),
            };
            let count = option('c').map_or(Ok(1), |it| number(&it))?;
            let request = format!("click {} {} {button} {count}", number(x)?, number(y)?);
            Desk::open("use")?.ask(&request)?;
        }
        ["move", x, y] => Desk::open("use")?.ask(&format!("move {} {}", number(x)?, number(y)?))?,
        ["drag", places @ ..] if places.len() == 4 => {
            let places: Result<Vec<i32>> = places.iter().map(|it| number(it)).collect();
            let places: Vec<String> = places?.iter().map(i32::to_string).collect();
            Desk::open("use")?.ask(&format!("drag {}", places.join(" ")))?;
        }
        ["scroll", x, y, lines] => {
            let request = format!("wheel {} {} 0 {}", number(x)?, number(y)?, number(lines)?);
            Desk::open("use")?.ask(&request)?;
        }
        ["type", text] => Desk::open("use")?.type_text(&text.replace("\\n", "\n"))?,
        ["key", keys] => {
            let request = desk::keys(keys)?;
            Desk::open("use")?.ask(&request)?;
        }
        [command @ ("activate" | "close"), window] => {
            Desk::open("use")?.ask(&format!("{command} {}", number(window)?))?;
        }
        ["allow", right @ ("look" | "use")] => drop(Desk::open(right)?),
        ["stop"] => Desk::connect()?.ask("stop")?,
        ["do", task @ ..] if !task.is_empty() => {
            let steps = option('s').map_or(Ok(40), |it| number(&it))?;
            let task = agent::Task {
                text: &task.join(" "),
                model: option('m').as_deref().map(str::to_owned),
                steps: steps.max(1) as usize,
                has_pictures: found.has('p'),
            };
            agent::run(&task)?;
        }
        _ => return Err("this needs other arguments; try 'screen --help'".into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    end_with_reader();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("screen: {error}");
            ExitCode::FAILURE
        }
    }
}
