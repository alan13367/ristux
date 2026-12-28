//! The page for networks without a cable. The service `wifi` does the work, and people at the
//! computer may ask it without another password.

use std::{
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

use ristux_language::tr;
use ristux_toolkit::{
    Element, button, column, field, icon, main_button, row, space, switch, text, theme::Paint,
};
use ristux_wifi::{
    ask::{self, Access, Entry, Refusal, Stage, Status, Watch, bars},
    saved::escaped,
    station::Problem,
};

use ristux_shell::parts::{group, setting};

use crate::Message;

#[derive(Clone, Debug)]
pub enum Wish {
    Turn(bool),
    Search,
    /// Joins a network, or asks for its password before.
    Choose(Vec<u8>),
    /// A network that does not say its name.
    Hidden,
    Name(String),
    Password(String),
    Join,
    Cancel,
    Leave,
    Forget(Vec<u8>),
    /// The service or a thread has said something.
    News,
}

/// What somebody types to join a network.
#[derive(Default)]
struct Form {
    /// None for one that hides its name, which is typed, too.
    network: Option<Vec<u8>>,
    name: String,
    password: String,
}

type Answer = Result<(), String>;

pub struct Wifi {
    status: Status,
    networks: Vec<Entry>,
    watch: Option<Watch>,
    form: Option<Form>,
    /// The network that a thread is joining now.
    joining: Option<Vec<u8>>,
    problem: Option<String>,
    answers: (Sender<Answer>, Receiver<Answer>),
    /// Wakes the window when a thread is done.
    bell: Option<(UnixStream, UnixStream)>,
}

fn wish(wish: Wish) -> Message {
    Message::Wifi(wish)
}

fn text_of(refusal: &Refusal) -> String {
    let text = match refusal {
        Refusal::NotAllowed => tr!("Only people at the computer can change this."),
        Refusal::BadPassword => tr!("The password has 8 to 63 letters without accents."),
        Refusal::Problem(Problem::WrongPassword) => tr!("The password is wrong."),
        Refusal::Problem(Problem::NeedsPassword) => tr!("This network wants a password."),
        Refusal::Problem(Problem::NotFound) => tr!("This network is not there."),
        Refusal::Problem(Problem::NotSupported) => {
            tr!("This network wants something that Ristux cannot do yet.")
        }
        Refusal::Problem(Problem::Suspicious) => {
            tr!("This network is not protected as it should be. Somebody may have copied its name.")
        }
        Refusal::Problem(Problem::NoAnswer | Problem::Refused(_)) => {
            tr!("The network does not let this computer in.")
        }
        // Somebody has chosen something else in between.
        Refusal::Problem(Problem::Lost) => "",
        Refusal::NoRadio | Refusal::Unknown => tr!("The radio does not work."),
    };
    text.to_owned()
}

impl Wifi {
    pub fn new() -> Self {
        let bell = UnixStream::pair().ok().filter(|(end, _)| end.set_nonblocking(true).is_ok());
        Self {
            status: Status::default(),
            networks: Vec::new(),
            watch: None,
            form: None,
            joining: None,
            problem: None,
            answers: channel(),
            bell,
        }
    }

    /// The page is shown now.
    pub fn show(&mut self) {
        self.form = None;
        self.problem = None;
        self.read();
        self.work(|| ask::list(true).map(|_| Ok(())));
    }

    /// Looks again, also if the service was started later.
    pub fn read(&mut self) {
        if self.watch.is_none() {
            self.watch = Watch::new().ok();
        }
        self.status = ask::status().unwrap_or_default();
        self.networks = ask::list(false).unwrap_or_default();
    }

    pub fn files(&self) -> Vec<BorrowedFd<'_>> {
        let watch = self.watch.iter().map(AsFd::as_fd);
        watch.chain(self.bell.iter().map(|(end, _)| end.as_fd())).collect()
    }

    /// Asks the service in a thread, because it can take some seconds.
    fn work(&self, f: impl FnOnce() -> std::io::Result<Result<(), Refusal>> + Send + 'static) {
        let sender = self.answers.0.clone();
        let bell = self.bell.as_ref().and_then(|(_, end)| end.try_clone().ok());
        thread::spawn(move || {
            let answer = match f() {
                Ok(answer) => answer.map_err(|refusal| text_of(&refusal)),
                Err(_) => Err(tr!("The service for this does not run.").to_owned()),
            };
            let _ = sender.send(answer);
            if let Some(mut bell) = bell {
                let _ = bell.write_all(&[0]);
            }
        });
    }

    fn join(&mut self, name: Vec<u8>, password: String, is_hidden: bool) {
        self.problem = None;
        self.joining = Some(name.clone());
        self.work(move || ask::join(&name, &password, is_hidden));
    }

    pub fn update(&mut self, wish: Wish) {
        match wish {
            Wish::Turn(is_on) => self.work(move || ask::turn(is_on)),
            Wish::Search => self.work(|| ask::list(true).map(|_| Ok(()))),
            Wish::Choose(name) => {
                self.problem = None;
                let entry = self.networks.iter().find(|entry| entry.name == name);
                let is_open = entry.is_some_and(|it| it.is_known || it.access == Access::Open);
                if is_open {
                    self.form = None;
                    self.join(name, String::new(), false);
                } else {
                    self.form = Some(Form {
                        network: Some(name),
                        ..Form::default()
                    });
                }
            }
            Wish::Hidden => self.form = Some(Form::default()),
            Wish::Name(name) => {
                if let Some(form) = &mut self.form {
                    form.name = name;
                }
            }
            Wish::Password(password) => {
                if let Some(form) = &mut self.form {
                    form.password = password;
                }
            }
            Wish::Join => {
                if let Some(form) = &mut self.form {
                    let is_hidden = form.network.is_none();
                    let typed = form.name.clone().into_bytes();
                    let name = form.network.clone().unwrap_or(typed);
                    let password = std::mem::take(&mut form.password);
                    if !name.is_empty() {
                        self.join(name, password, is_hidden);
                    }
                }
            }
            Wish::Cancel => self.form = None,
            Wish::Leave => self.work(ask::leave),
            Wish::Forget(name) => self.work(move || ask::forget(&name)),
            Wish::News => self.hear(),
        }
    }

    fn hear(&mut self) {
        if let Some((end, _)) = &mut self.bell {
            let _ = end.read(&mut [0; 64]);
        }
        // Without the service, the next look at the page tries again.
        if self.watch.as_mut().is_some_and(|watch| watch.news().is_err()) {
            self.watch = None;
        }
        while let Ok(answer) = self.answers.1.try_recv() {
            let has_joined = self.joining.is_some() && answer.is_ok();
            if has_joined {
                self.form = None;
            }
            self.problem = answer.err().filter(|problem| !problem.is_empty());
        }
        self.read();
        if self.status.stage != Stage::Joining {
            self.joining = None;
        }
    }

    pub fn view(&self) -> Element<Message> {
        if !ask::is_there() {
            let comment = tr!("This computer has none, or there is no driver for it");
            return group([setting(tr!("No radio for Wi-Fi"), comment, space())]);
        }
        let is_on = self.status.stage != Stage::Off;
        let state = match self.status.stage {
            Stage::Off => tr!("Off").to_owned(),
            Stage::Broken => tr!("It does not work: {}", self.status.problem),
            Stage::Free if self.status.is_searching => tr!("Looking for networks…").to_owned(),
            Stage::Free => tr!("Not connected").to_owned(),
            Stage::Joining => tr!("Connecting to {}…", escaped(&self.status.name)),
            Stage::Joined => tr!("Connected to {}", escaped(&self.status.name)),
        };
        let toggle = switch(is_on, wish(Wish::Turn(!is_on)));
        let mut parts = vec![group([setting(tr!("Wi-Fi"), &state, toggle)])];
        if let Some(problem) = &self.problem {
            let sign = icon("triangle-alert", 18).paint(Paint::Danger);
            let line = row([sign, text(&**problem).wrapped().wide()]);
            parts.push(line.gap(12).wide().padding(10, 14).radius(10).border(Paint::Danger));
        }
        if matches!(self.status.stage, Stage::Off | Stage::Broken) {
            return column(parts).gap(16).wide();
        }
        let networks = self.networks.iter().flat_map(|entry| {
            let is_asked = self.form.as_ref().is_some_and(|form| {
                form.network.as_ref() == Some(&entry.name)
            });
            [Some(self.network(entry)), is_asked.then(|| self.form(false))]
        });
        let mut list: Vec<_> = networks.flatten().collect();
        if list.is_empty() {
            list.push(setting(tr!("No networks yet"), "", space()));
        }
        parts.push(group(list));

        let look = button(tr!("Search again"), wish(Wish::Search)).off(self.status.is_searching);
        let hidden = button(tr!("Hidden network…"), wish(Wish::Hidden));
        parts.push(row([hidden, space().wide(), look]).wide());
        if self.form.as_ref().is_some_and(|form| form.network.is_none()) {
            parts.push(group([self.form(true)]));
        }
        column(parts).gap(16).wide()
    }

    fn network(&self, entry: &Entry) -> Element<Message> {
        let name = escaped(&entry.name);
        let comment = match (entry.is_joined, entry.access) {
            (true, _) => tr!("Connected"),
            (_, Access::Unsupported) => tr!("Not supported yet"),
            _ if entry.is_known => tr!("Known"),
            (_, Access::Open) => tr!("Open: others can read what is sent"),
            (_, Access::Password) => "",
        };
        let mut controls = Vec::new();
        if entry.is_known {
            let forget = wish(Wish::Forget(entry.name.clone()));
            controls.push(button(tr!("Forget"), forget).name(tr!("Forget {}", name)));
        }
        if entry.is_joined {
            controls.push(button(tr!("Disconnect"), wish(Wish::Leave)));
        } else {
            let is_joining = self.joining.as_ref() == Some(&entry.name);
            let label = if is_joining { tr!("Connecting…") } else { tr!("Connect") };
            let connect = button(label, wish(Wish::Choose(entry.name.clone())));
            let is_off = is_joining || entry.access == Access::Unsupported;
            controls.push(connect.name(tr!("Connect to {}", name)).off(is_off));
        }
        if entry.access != Access::Open {
            controls.insert(0, icon("lock", 16).paint(Paint::Dim));
        }
        let sign = strength(bars(entry.signal));
        let line = setting(&name, comment, row(controls).gap(8)).padding(0, 0);
        row([sign, line]).gap(14).wide().padding(12, 16)
    }

    fn form(&self, has_name: bool) -> Element<Message> {
        let Some(form) = &self.form else {
            return space();
        };
        let mut parts = Vec::new();
        if has_name {
            let name = |text| wish(Wish::Name(text));
            parts.push(field(&*form.name, tr!("Name of the network"), name).focused());
        }
        let password = |text| wish(Wish::Password(text));
        let password = field(&*form.password, tr!("Password"), password).secret();
        let password = password.submit(wish(Wish::Join));
        parts.push(if has_name { password } else { password.focused() });
        let buttons = [
            space().wide(),
            button(tr!("Cancel"), wish(Wish::Cancel)),
            main_button(tr!("Connect"), wish(Wish::Join)).off(self.joining.is_some()),
        ];
        parts.push(row(buttons).gap(8).wide());
        column(parts).gap(10).wide().padding(12, 16)
    }
}

/// Four bars, as many of them bright as the signal is good.
fn strength(bars: u8) -> Element<Message> {
    let bar = |index: u8| {
        let paint = if index < bars { Paint::Accent } else { Paint::Border };
        let height = 5 + 4 * i32::from(index);
        let above = space().size(4, 17 - height);
        column([above, space().size(4, height).radius(1).fill(paint)])
    };
    row([0, 1, 2, 3].map(bar)).gap(2)
}
