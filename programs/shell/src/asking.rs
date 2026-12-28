//! The question before something changes the whole computer, with the password for `sudo`, and the
//! thread that does it.

use ristux_language::tr;
use ristux_toolkit::{
    Align, Element, Length, button, column, field, keys, layers, main_button, row, space, text,
    theme::Paint,
    title,
    window::Key,
};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{Receiver, Sender, channel},
    thread,
};

use crate::{
    errand::{self, Change},
    parts::dim,
};

#[derive(Clone, Debug)]
pub enum Answer {
    Password(String),
    Proof(String),
    Confirm,
    Cancel,
    /// The thread has said something.
    News,
}

enum News {
    Line(String),
    /// Whether `sudo` wants a password.
    Asks(bool),
    End(Result<(), String>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// It is not known yet whether there has to be a password.
    Looking,
    Asks {
        needs_password: bool,
    },
    Works,
}

struct Question {
    change: Change,
    stage: Stage,
    problem: Option<String>,
    /// What the command has said last.
    line: String,
    password: String,
    proof: String,
}

impl Question {
    fn is_proven(&self) -> bool {
        let wanted = self.change.proof.as_ref();
        wanted.is_none_or(|wanted| *wanted == self.proof.trim())
    }
}

/// How something ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum End {
    /// With what to tell the user.
    Done(String),
    /// The question is still there, because somebody can try again.
    Failed,
    /// Something that the user may do without a password, which is not asked again.
    Refused(String),
}

pub struct Asking {
    question: Option<Question>,
    news: (Sender<News>, Receiver<News>),
    /// Wakes the window when there are news.
    bell: Option<(UnixStream, UnixStream)>,
}

impl Default for Asking {
    fn default() -> Self {
        let bell = UnixStream::pair().ok();
        let bell = bell.filter(|(end, _)| end.set_nonblocking(true).is_ok());
        Self {
            question: None,
            news: channel(),
            bell,
        }
    }
}

impl Asking {
    pub fn file(&self) -> Option<BorrowedFd<'_>> {
        self.bell.as_ref().map(|(end, _)| end.as_fd())
    }

    pub fn is_open(&self) -> bool {
        self.question.is_some()
    }

    /// What the question is about.
    pub fn change(&self) -> Option<&Change> {
        self.question.as_ref().map(|question| &question.change)
    }

    /// Whether a command runs now, which is not stopped in the middle.
    pub fn is_working(&self) -> bool {
        self.question.as_ref().is_some_and(|it| it.stage == Stage::Works)
    }

    pub fn ask(&mut self, change: Change) {
        let is_ready = change.is_own && change.warning.is_none();
        let stage = match change.is_own {
            true => Stage::Asks { needs_password: false },
            false => Stage::Looking,
        };
        let is_own = change.is_own;
        self.question = Some(Question {
            change,
            stage,
            problem: None,
            line: String::new(),
            password: String::new(),
            proof: String::new(),
        });
        if is_ready {
            self.work();
        } else if !is_own {
            self.start(|tell| tell(News::Asks(errand::needs_password())));
        }
    }

    /// Does something in a thread, because the window has to go on.
    fn start(&mut self, work: impl FnOnce(&dyn Fn(News)) + Send + 'static) {
        let bell = self.bell.as_ref().and_then(|(_, end)| end.try_clone().ok());
        let news = self.news.0.clone();
        thread::spawn(move || {
            work(&|new| {
                let _ = news.send(new);
                if let Some(mut bell) = bell.as_ref() {
                    let _ = bell.write_all(b".");
                }
            });
        });
    }

    fn work(&mut self) {
        let Some(question) = &mut self.question else {
            return;
        };
        let needs_password = question.stage == Stage::Asks { needs_password: true };
        let password = std::mem::take(&mut question.password);
        let password = needs_password.then_some(password);
        question.stage = Stage::Works;
        question.problem = None;
        question.line.clear();
        let change = question.change.clone();
        self.start(move |tell| {
            let result = change.run(password.as_deref(), &mut |line| {
                tell(News::Line(line.into()));
            });
            tell(News::End(result));
        });
    }

    /// Goes on with what the user answered, and returns how it ended once it does.
    pub fn update(&mut self, answer: Answer) -> Option<End> {
        match answer {
            Answer::Password(password) => self.question.as_mut()?.password = password,
            Answer::Proof(proof) => self.question.as_mut()?.proof = proof,
            Answer::Confirm => {
                let question = self.question.as_ref()?;
                if matches!(question.stage, Stage::Asks { .. }) && question.is_proven() {
                    self.work();
                }
            }
            Answer::Cancel => {
                if !self.is_working() {
                    self.question = None;
                }
            }
            Answer::News => return self.hear(),
        }
        None
    }

    fn hear(&mut self) -> Option<End> {
        if let Some((mut end, _)) = self.bell.as_ref().map(|(end, other)| (end, other)) {
            let mut bytes = [0; 256];
            while matches!(end.read(&mut bytes), Ok(1..)) {}
        }
        let mut result = None;
        while let Ok(news) = self.news.1.try_recv() {
            let Some(question) = &mut self.question else {
                // The user did not wait for the answer.
                continue;
            };
            match news {
                News::Line(line) => question.line = line,
                News::Asks(needs_password) => {
                    if question.stage == Stage::Looking {
                        question.stage = Stage::Asks { needs_password };
                    }
                }
                News::End(Ok(())) => {
                    let line = std::mem::take(&mut question.line);
                    let done = match question.change.has_answer && !line.is_empty() {
                        true => line,
                        false => tr!("{}: done", question.change.title),
                    };
                    self.question = None;
                    result = Some(End::Done(done));
                }
                News::End(Err(problem)) if question.change.is_own => {
                    self.question = None;
                    result = Some(End::Refused(problem));
                }
                News::End(Err(problem)) => {
                    question.problem = Some(problem);
                    question.stage = Stage::Asks { needs_password: true };
                    result = Some(End::Failed);
                }
            }
        }
        result
    }

    /// Escape and Enter are for the question while there is one.
    pub fn key(&self, key: &Key, is_typing: bool) -> Option<Answer> {
        match key.code {
            _ if !self.is_open() => None,
            keys::ESCAPE => Some(Answer::Cancel),
            keys::ENTER | keys::KEYPAD_ENTER if !is_typing && !key.is_repeated => {
                Some(Answer::Confirm)
            }
            _ => None,
        }
    }

    /// Shows the question above everything else in a window, which nobody can use until it is
    /// answered.
    pub fn over<M: 'static>(&self, all: Element<M>, wish: fn(Answer) -> M) -> Element<M> {
        let question = self.question.as_ref().map(|question| {
            let shade = space().fill_all().fill(Paint::Own(0x6000_0000));
            [
                shade.quiet().on_press(move |_, _| wish(Answer::News)),
                card(question, wish),
            ]
        });
        layers([all].into_iter().chain(question.into_iter().flatten()))
            .fill_all()
            .centered()
    }
}

fn card<M: 'static>(question: &Question, wish: fn(Answer) -> M) -> Element<M> {
    let change = &question.change;
    let mut parts = vec![title(&*change.title).wrapped()];
    if let Some(warning) = &change.warning {
        parts.push(text(&**warning).paint(Paint::Danger).wrapped().wide());
    }
    let commands = column([dim(change.commands())])
        .wide()
        .padding(8, 12)
        .radius(8)
        .fill(Paint::Field);
    parts.push(commands);
    if let Some(problem) = &question.problem {
        parts.push(text(&**problem).paint(Paint::Danger).wrapped().wide());
    }
    let cancel = button(tr!("Cancel"), wish(Answer::Cancel));
    match question.stage {
        Stage::Looking => parts.push(row([space().wide(), cancel]).wide()),
        Stage::Asks { needs_password } => {
            if let Some(proof) = &change.proof {
                parts.push(dim(tr!("Type {} to show that you mean it", proof)));
                let typed = field(&*question.proof, &**proof, move |text| {
                    wish(Answer::Proof(text))
                });
                parts.push(typed.submit(wish(Answer::Confirm)).focused());
            }
            if needs_password {
                parts.push(dim(tr!("Your own password, as for sudo")));
                let password = field(&*question.password, tr!("Password"), move |text| {
                    wish(Answer::Password(text))
                });
                let password = password.secret().submit(wish(Answer::Confirm));
                parts.push(match change.proof {
                    Some(_) => password,
                    None => password.focused(),
                });
            }
            let go = main_button(tr!("Continue"), wish(Answer::Confirm));
            let go = go.off(!question.is_proven());
            parts.push(row([space().wide(), cancel, go]).gap(8).wide());
        }
        Stage::Works => {
            let line = match question.line.is_empty() {
                true => tr!("One moment..."),
                false => &*question.line,
            };
            parts.push(dim(line));
        }
    }
    column(parts)
        .gap(12)
        .across(Align::Start)
        .width(Length::Fixed(420))
        .padding(18, 18)
        .radius(12)
        .fill(Paint::Raised)
        .border(Paint::Border)
        .shadow()
        .quiet()
        .name("question")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errand::Step;
    use std::time::{Duration, Instant};

    fn wait(asking: &mut Asking) -> End {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(end) = asking.update(Answer::News) {
                return end;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("it did not end");
    }

    #[test]
    fn nothing_starts_without_its_proof() {
        let mut asking = Asking::default();
        let change = Change::new("Erase", [Step::new(["echo", "gone"])])
            .own()
            .with_answer()
            .warning("All is lost")
            .proof("sdb");
        asking.ask(change.clone());
        asking.update(Answer::Confirm);
        assert!(asking.is_open() && !asking.is_working());
        asking.update(Answer::Cancel);
        assert!(!asking.is_open());

        asking.ask(change);
        asking.update(Answer::Proof(" sdb ".into()));
        asking.update(Answer::Confirm);
        assert_eq!(wait(&mut asking), End::Done("gone".into()));
        assert!(!asking.is_open());
    }

    #[test]
    fn own_changes_begin_at_once() {
        let mut asking = Asking::default();
        asking.ask(Change::new("Fail", [Step::new(["false"])]).own());
        assert!(matches!(wait(&mut asking), End::Refused(_)));
    }
}
