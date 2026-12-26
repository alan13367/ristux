//! `xdg-open FILE|ADDRESS`: opens a file with the program for its kind, and an address with a browser.
//! Without one, it appears in a window, with a code that a phone can read, or in the terminal.

use ristux_language::tr;
use std::{
    env,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
};

use ristux_shell::{applications, code::Code, complain, start};
use ristux_toolkit::{
    Align, Element, Length, Program, column,
    drawing::paint::Picture,
    keys, main_button, picture, row, run,
    settings::Desktop,
    text,
    theme::Paint,
    window::{Key, Options, Selection, Window, files::from_addresses},
};

const NAME: &str = "xdg-open";
/// As the program of this name on Linux ends.
const WRONG_USE: u8 = 1;
const NOT_FOUND: u8 = 2;
const NO_PROGRAM: u8 = 3;
const FAILED: u8 = 4;
/// Shows the address, instead of starting another process that does.
const WINDOW: &str = "--window";
const CODE: i32 = 260;

#[derive(Clone, Debug)]
enum Message {
    Copy,
    Close,
}

struct Link {
    address: String,
    code: Option<Code>,
    picture: Option<Rc<Picture>>,
    is_copied: bool,
    is_over: bool,
}

impl Program for Link {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let hint = match self.picture {
            Some(_) => {
                tr!("There is no browser here yet. Read this with the camera of your phone:")
            }
            None => tr!("There is no browser here yet. Open this on another device:"),
        };
        let mut parts = vec![text(hint).wrapped()];
        if let Some(code) = &self.picture {
            parts.push(row([picture(Rc::clone(code))]).wide().along(Align::Middle));
        }
        parts.push(text(&*self.address).paint(Paint::Dim).wrapped());
        let label = if self.is_copied {
            tr!("Copied")
        } else {
            tr!("Copy")
        };
        let buttons = [
            ristux_toolkit::button(label, Message::Copy),
            main_button(tr!("Close"), Message::Close),
        ];
        parts.push(row(buttons).wide().gap(8).along(Align::End));
        column(parts)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(20, 20)
            .gap(12)
            .fill(Paint::Window)
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::Copy => {
                window.copy(Selection::Clipboard, &self.address);
                self.is_copied = true;
            }
            Message::Close => self.is_over = true,
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        (key.code == keys::ESCAPE).then_some(Message::Close)
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        let largest = ristux_toolkit::pixels(desktop, CODE);
        self.picture = self.code.as_ref().map(|it| Rc::new(it.picture(largest)));
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

fn show(address: &str) -> ExitCode {
    let code = Code::new(address);
    let height = if code.is_some() { 440 } else { 220 };
    let link = Link {
        address: address.to_owned(),
        code,
        picture: None,
        is_copied: false,
        is_over: false,
    };
    let result = run(link, |desktop| {
        let px = |length| ristux_toolkit::pixels(desktop, length);
        Window::new(&Options {
            title: tr!("Open a link"),
            name: NAME,
            size: (px(400), px(height)),
            smallest: (px(320), px(200)),
        })
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(FAILED, &error),
    }
}

fn fail(status: u8, error: &dyn std::fmt::Display) -> ExitCode {
    complain(NAME, error);
    status.into()
}

/// Whether this is an address such as `https://example.org`, and not the name of a file.
fn is_address(text: &str) -> bool {
    text.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|first: char| first.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|it| it.is_ascii_alphanumeric() || "+-.".contains(it))
    })
}

fn open_address(address: &str) -> ExitCode {
    // They could change what the terminal shows, or hide where the link goes.
    if address.chars().any(char::is_control) {
        return fail(WRONG_USE, &tr!("the address has control characters"));
    }
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        match start::open_address(&applications::with_hidden(), address) {
            Some(Ok(())) => return ExitCode::SUCCESS,
            // The code still helps.
            Some(Err(error)) => complain(NAME, &error),
            None => {}
        }
        let command = [NAME, WINDOW, address].map(str::to_owned);
        return match start::start(&command, None) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(FAILED, &error),
        };
    }
    if !io::stdout().is_terminal() {
        return fail(NO_PROGRAM, &tr!("there is no desktop to show {}", address));
    }
    if let Some(code) = Code::new(address) {
        print!("{}", code.text());
    }
    println!("There is no browser for the terminal. Open this on another device:\n{address}");
    ExitCode::SUCCESS
}

fn open_file(path: &Path) -> ExitCode {
    // The program starts in the directory of the file.
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(error) => return fail(NOT_FOUND, &format!("{}: {error}", path.display())),
    };
    match start::open(&applications::with_hidden(), &path) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(NO_PROGRAM, &format!("{}: {error}", path.display())),
    }
}

fn main() -> ExitCode {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let words: Vec<_> = arguments.iter().map(|it| it.to_string_lossy()).collect();
    match words.iter().map(|it| &**it).collect::<Vec<_>>()[..] {
        ["--help"] => {
            println!(
                "usage: xdg-open FILE|ADDRESS\n\n\
                 Opens a file with the program for its kind, and an address with the browser. If\n\
                 there is none, the address is shown with a code that a phone can read."
            );
            ExitCode::SUCCESS
        }
        ["--version"] => {
            println!("xdg-open {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        [WINDOW, address] => show(address),
        // One that begins with a dash is an option that this program does not have.
        [one] if !one.is_empty() && !one.starts_with('-') => match from_addresses(one).pop() {
            Some(path) => open_file(&path),
            None if is_address(one) && !Path::new(one).exists() => open_address(one),
            None => open_file(&PathBuf::from(&arguments[0])),
        },
        _ => {
            eprintln!("usage: xdg-open FILE|ADDRESS");
            WRONG_USE.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_told_from_files() {
        for address in ["https://example.org/a?b=c", "mailto:a@b", "x-a+b.1:c"] {
            assert!(is_address(address), "{address}");
        }
        for file in ["a.txt", "/a:b", "dir/a:b", "1:2", ":a", ""] {
            assert!(!is_address(file), "{file}");
        }
    }
}
