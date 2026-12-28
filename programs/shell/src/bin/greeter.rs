//! `greeter`: shows who can log in, and sends what somebody types to `seat`, which decides. It runs
//! as a user of its own, who may do nothing, and before anybody has logged in. With `--lock`, it is
//! what the desktop shows while the screen is locked, and asks only for the password of its user.

use ristux_language::tr;
use std::{
    env, fs, io,
    os::{
        fd::{AsFd, BorrowedFd, FromRawFd},
        unix::net::UnixStream,
    },
    process::ExitCode,
    rc::Rc,
    time::Duration,
};

use ristux_shell::{
    Wish, ask, complain,
    status::{Time, day_name, month_name},
};
use ristux_toolkit::{
    Align, Element, Length, Program, column,
    drawing::{logo, paint::Picture},
    field, icon, icon_button, keys, layers, main_button, picture, row, run_panel,
    settings::Desktop,
    space, text,
    theme::Paint,
    title,
    window::{Key, Keys, Layer, Place, Window},
};

const WIDTH: i32 = 360;
/// Names that have no room are typed.
const MOST_USERS: usize = 5;

#[derive(Clone, Debug, Eq, PartialEq)]
struct User {
    name: String,
    title: String,
}

/// Those that are people, and may use a shell.
fn users(passwd: &str) -> Vec<User> {
    let users = passwd.lines().filter_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let number: u32 = fields.nth(1)?.parse().ok()?;
        let title = fields.nth(1)?.split(',').next()?;
        let shell = fields.nth(1)?;
        let may_log_in = !shell.ends_with("/false") && !shell.ends_with("/nologin");
        ((1000..60000).contains(&number) && may_log_in).then(|| User {
            name: name.into(),
            title: if title.is_empty() { name } else { title }.into(),
        })
    });
    users.take(MOST_USERS).collect()
}

/// The one with this number, whoever that is.
fn user(passwd: &str, number: u32) -> User {
    let mut lines = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>());
    let line = lines.find(|it| it.get(2).and_then(|it| it.parse().ok()) == Some(number));
    let field = |place: usize| line.as_ref().and_then(|line| line.get(place).copied());
    let name = field(0).unwrap_or("nobody");
    let title = field(4).and_then(|it| it.split(',').next()).unwrap_or("");
    User {
        name: name.into(),
        title: if title.is_empty() { name } else { title }.into(),
    }
}

/// What `seat` says about a name and a password.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Answer {
    Welcome,
    Wrong,
    Closed,
    /// The password was right, but there has to be a new one.
    Old,
    Refused,
}

impl Answer {
    fn new(bytes: &[u8]) -> Option<Self> {
        Some(match bytes {
            b"welcome" => Self::Welcome,
            b"wrong" => Self::Wrong,
            b"closed" => Self::Closed,
            b"old" => Self::Old,
            b"refused" => Self::Refused,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
enum Message {
    Choose(usize),
    Move(i32),
    Name(String),
    Password(String),
    New(String),
    Repeated(String),
    Send,
    /// `seat` has something to say.
    Heard,
    Ask(&'static str),
    Tick,
}

struct Greeter {
    seat: UnixStream,
    users: Vec<User>,
    /// The place in the list, or the one after it for a name that is typed.
    chosen: usize,
    name: String,
    password: String,
    new: String,
    repeated: String,
    needs_new: bool,
    is_waiting: bool,
    problem: Option<&'static str>,
    has_24_hours: bool,
    is_over: bool,
    /// The screen of the only user is locked.
    is_lock: bool,
    logo: Rc<Picture>,
}

impl Greeter {
    fn new(seat: UnixStream, users: Vec<User>, is_lock: bool) -> Self {
        Self {
            seat,
            users,
            chosen: 0,
            name: String::new(),
            password: String::new(),
            new: String::new(),
            repeated: String::new(),
            needs_new: false,
            is_waiting: false,
            problem: None,
            has_24_hours: true,
            is_over: false,
            is_lock,
            logo: Rc::new(logo::tile(64)),
        }
    }

    fn forget(&mut self) {
        self.password.clear();
        self.new.clear();
        self.repeated.clear();
        self.needs_new = false;
    }

    fn choose(&mut self, number: usize) {
        if number != self.chosen {
            self.chosen = number;
            self.problem = None;
            self.forget();
        }
    }

    /// What to send, or what is missing.
    fn request(&self) -> Result<Vec<u8>, &'static str> {
        let name = match self.users.get(self.chosen) {
            Some(user) => user.name.as_str(),
            None => self.name.trim(),
        };
        if name.is_empty() {
            return Err(tr!("Type your user name."));
        }
        let mut request = [name.as_bytes(), b"\0", self.password.as_bytes()].concat();
        if self.needs_new {
            if self.new.is_empty() {
                return Err(tr!("Choose a new password."));
            }
            if self.new != self.repeated {
                return Err(tr!("The new passwords are not the same."));
            }
            request.push(0);
            request.extend(self.new.as_bytes());
        }
        Ok(request)
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Err(error) = io::Write::write_all(&mut self.seat, bytes) {
            complain("greeter", &error);
            self.is_over = true;
        }
    }

    fn hear(&mut self) {
        let mut bytes = [0; 64];
        let len = io::Read::read(&mut self.seat, &mut bytes).unwrap_or(0);
        if len == 0 {
            // Nobody is there to ask.
            self.is_over = true;
            return;
        }
        self.is_waiting = false;
        self.problem = match Answer::new(&bytes[..len]) {
            Some(Answer::Welcome) => {
                self.is_over = true;
                if self.is_lock
                    && let Err(error) = ask(Wish::Unlocked)
                {
                    complain("greeter", &error);
                }
                None
            }
            Some(Answer::Old) => {
                self.needs_new = true;
                Some(tr!("Your password has expired. Choose a new one."))
            }
            Some(Answer::Refused) => {
                self.new.clear();
                self.repeated.clear();
                Some(tr!("Choose another new password."))
            }
            Some(Answer::Closed) => {
                self.forget();
                Some(tr!("This account has expired."))
            }
            Some(Answer::Wrong) | None => {
                self.forget();
                Some(tr!("The name or the password is wrong."))
            }
        };
    }

    fn user(&self, number: usize) -> Element<Message> {
        let (sign, name) = match self.users.get(number) {
            Some(user) => ("user", &*user.title),
            None => ("pencil", tr!("Another user")),
        };
        let row = row([icon(sign, 20), title(name).wide()])
            .gap(12)
            .wide()
            .height(Length::Fixed(44))
            .padding(0, 12)
            .radius(9)
            .on_click(Message::Choose(number));
        match number == self.chosen {
            true => row.fill(Paint::Chosen),
            false => row,
        }
    }

    fn card(&self) -> Element<Message> {
        let mut parts: Vec<Element<Message>> = Vec::new();
        let count = self.users.len() + usize::from(!self.is_lock);
        parts.extend((0..count).map(|number| self.user(number)));
        parts.push(space().height(Length::Fixed(6)));
        let is_typed = self.chosen == self.users.len();
        if is_typed {
            let name = field(&*self.name, tr!("User name"), Message::Name).name("name");
            parts.push(name.submit(Message::Send).focused());
        }
        // Each user has a field of their own, so that it gets the keyboard.
        let secret = |value: &str, hint: &str, name: String, change: fn(String) -> Message| {
            field(value, hint, change)
                .name(name)
                .secret()
                .submit(Message::Send)
        };
        if self.needs_new {
            let new = secret(&self.new, tr!("New password"), "new".into(), Message::New);
            parts.push(new.focused());
            let again = tr!("New password again");
            parts.push(secret(
                &self.repeated,
                again,
                "again".into(),
                Message::Repeated,
            ));
        } else {
            let name = format!("password {}", self.chosen);
            let password = secret(&self.password, tr!("Password"), name, Message::Password);
            parts.push(match is_typed {
                true => password,
                false => password.focused(),
            });
        }
        if let Some(problem) = self.problem {
            parts.push(text(problem).wrapped().wide());
        }
        let label = match (self.is_waiting, self.is_lock) {
            (true, _) => tr!("One moment"),
            (false, true) => tr!("Unlock"),
            (false, false) => tr!("Log in"),
        };
        let button = main_button(label, Message::Send).wide();
        parts.push(button.off(self.is_waiting));
        column(parts)
            .gap(8)
            .width(Length::Fixed(WIDTH))
            .padding(16, 16)
            .radius(14)
            .fill(Paint::Raised)
            .border(Paint::Border)
            .shadow()
    }
}

impl Program for Greeter {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let now = Time::now();
        let date = format!(
            "{}, {} {}",
            day_name(now.weekday),
            now.day,
            month_name(now.month)
        );
        let clock = now.clock(self.has_24_hours, false);
        let clock = column([title(clock).text_size(44.0), text(date).text_size(16.0)])
            .gap(4)
            .across(Align::Middle)
            .padding(8, 24)
            .radius(14)
            .fill(Paint::Raised);
        let buttons = row([
            icon_button("rotate-cw", Message::Ask("restart")),
            icon_button("power", Message::Ask("power-off")),
        ])
        .gap(4)
        .padding(4, 4)
        .radius(12)
        .fill(Paint::Raised);
        let logo = picture(Rc::clone(&self.logo));
        let card = column([logo, clock, self.card()]).gap(24).centered().fill_all();
        if self.is_lock {
            return card;
        }
        layers([
            card,
            column([row([buttons]).along(Align::End).wide()])
                .along(Align::End)
                .padding(16, 16)
                .fill_all(),
        ])
        .fill_all()
    }

    fn update(&mut self, message: Message, _: &mut Window) {
        match message {
            Message::Choose(number) => self.choose(number),
            Message::Move(by) => {
                let count = self.users.len() as i32 + 1;
                self.choose((self.chosen as i32 + by).rem_euclid(count) as usize);
            }
            // What was typed belongs to the question that was sent.
            _ if self.is_waiting && !matches!(message, Message::Heard | Message::Ask(_)) => {}
            Message::Name(name) => self.name = name,
            Message::Password(password) => self.password = password,
            Message::New(password) => self.new = password,
            Message::Repeated(password) => self.repeated = password,
            Message::Send => match self.request() {
                Ok(request) => {
                    self.is_waiting = true;
                    self.problem = None;
                    self.send(&request);
                }
                Err(problem) => self.problem = Some(problem),
            },
            Message::Heard => self.hear(),
            Message::Ask(wish) => self.send(wish.as_bytes()),
            Message::Tick => {}
        }
    }

    fn key(&self, key: &Key, _: bool) -> Option<Message> {
        match key.code {
            _ if self.is_waiting || self.is_lock => None,
            keys::UP => Some(Message::Move(-1)),
            keys::DOWN => Some(Message::Move(1)),
            _ => None,
        }
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        vec![(self.seat.as_fd(), Message::Heard)]
    }

    /// The clock shows minutes.
    fn timer(&self) -> Option<(Duration, Message)> {
        let rest = 60 - Time::now().second.clamp(0, 59);
        Some((Duration::from_secs(rest as u64), Message::Tick))
    }

    fn settings(&mut self, desktop: &Desktop, _: &mut Window) {
        self.has_24_hours = desktop.has_24_hours;
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

/// The socket to `seat`.
fn seat() -> Option<UnixStream> {
    let number: i32 = env::var("RISTUX_LOGIN").ok()?.parse().ok()?;
    // SAFETY: `seat` has opened it for this program, and nothing else here knows the number.
    (number > 2).then(|| unsafe { UnixStream::from_raw_fd(number) })
}

fn main() -> ExitCode {
    let Some(seat) = seat() else {
        complain("greeter", &"this has to be started by `seat`");
        return ExitCode::FAILURE;
    };
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let place = Place {
        layer: Layer::Overlay,
        size: (0, 0),
        sides: [true; 4],
        margin: [0; 4],
        room: 0,
        keys: Keys::Always,
    };
    let is_lock = env::args().nth(1).as_deref() == Some("--lock");
    let users = match is_lock {
        // SAFETY: this only asks.
        true => vec![user(&passwd, unsafe { libc::getuid() })],
        false => users(&passwd),
    };
    let greeter = Greeter::new(seat, users, is_lock);
    match run_panel(greeter, |_| Window::new_panel("greeter", &place)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain("greeter", &error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
        greeter:x:60:60:Login screen:/:/bin/false\n\
        ana:x:1000:1000:Ana María,,,:/home/ana:/bin/bash\n\
        bob:x:1001:1001::/home/bob:/bin/sh\n\
        web:x:1002:1002:Web:/srv:/usr/sbin/nologin\n\
        broken line\n";

    #[test]
    fn only_people_are_shown() {
        let users = users(PASSWD);
        let names: Vec<(&str, &str)> = users.iter().map(|it| (&*it.name, &*it.title)).collect();
        assert_eq!(names, [("ana", "Ana María"), ("bob", "bob")]);
        assert_eq!(user(PASSWD, 1000), users[0]);
        assert_eq!(user(PASSWD, 0).name, "root");
        assert_eq!(user(PASSWD, 7).name, "nobody");
    }

    #[test]
    fn answers_change_what_is_asked() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut greeter = Greeter::new(ours, users(PASSWD), false);
        let mut answer = |greeter: &mut Greeter, answer: &[u8]| {
            io::Write::write_all(&mut theirs, answer).unwrap();
            greeter.hear();
        };
        greeter.choose(1);
        greeter.password = "first".into();
        assert_eq!(greeter.request().unwrap(), b"bob\0first");
        answer(&mut greeter, b"wrong");
        assert_eq!(greeter.request().unwrap(), b"bob\0");
        assert!(greeter.problem.is_some());
        greeter.password = "first".into();
        answer(&mut greeter, b"old");
        assert!(greeter.request().is_err());
        greeter.new = "second".into();
        assert!(greeter.request().is_err());
        greeter.repeated = "second".into();
        assert_eq!(greeter.request().unwrap(), b"bob\0first\0second");
        // Another user starts from the beginning.
        greeter.choose(2);
        assert!(greeter.request().is_err());
        greeter.name = " eve ".into();
        assert_eq!(greeter.request().unwrap(), b"eve\0");
        answer(&mut greeter, b"welcome");
        assert!(greeter.is_over);
    }
}
