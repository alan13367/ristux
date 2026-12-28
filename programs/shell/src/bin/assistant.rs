//! `assistant TASK`: lets a model do something on the desktop, and shows its steps at the corner of
//! the screen. The work is done by `screen do`, for which the user is asked as for any other
//! program. The model does not see this panel.

use std::{
    env,
    io::{self, PipeReader, Read},
    os::fd::{AsFd, BorrowedFd},
    process::{Child, Command, ExitCode, Stdio},
};

use ristux_language::tr;
use ristux_shell::complain;
use ristux_toolkit::{
    Align, Element, Length, Program, column, icon, icon_button, pixels, row, run_panel,
    settings::{Desktop, Side},
    text,
    theme::Paint,
    title,
    window::{Keys, Layer, Place, Window},
};

const WIDTH: i32 = 420;
const GAP: i32 = 10;
const LINE: i32 = 18;
const LETTERS_IN_LINE: usize = 38;
const MOST_LINES: usize = 12;
/// The last steps are enough to follow it.
const MOST_STEPS: usize = 4;

#[derive(Clone, Copy, Debug)]
enum Message {
    News,
    Close,
}

struct Assistant {
    task: String,
    settings: Desktop,
    child: Child,
    /// Until it has ended.
    output: Option<PipeReader>,
    /// The start of a line that has not arrived completely.
    rest: Vec<u8>,
    steps: Vec<String>,
    /// What the model says at the end, or what went wrong.
    answer: String,
    has_failed: bool,
    is_over: bool,
}

/// What is said about a step in a line of `screen do`, or nothing if it is something else.
fn step(line: &str) -> Option<&str> {
    let (number, rest) = line.split_once(". {")?;
    number.parse::<u32>().ok()?;
    let (act, why) = rest.rsplit_once("}  ").unwrap_or((rest, ""));
    Some(if why.is_empty() { act } else { why })
}

/// About as many lines as the text needs.
fn lines(text: &str) -> usize {
    let lines = text
        .lines()
        .map(|line| line.chars().count().div_ceil(LETTERS_IN_LINE).max(1));
    lines.sum::<usize>().min(MOST_LINES)
}

impl Assistant {
    fn new(task: String) -> io::Result<Self> {
        // Only this program may use the connection that the desktop has opened for it.
        let of_desktop = env::var("WAYLAND_SOCKET").ok();
        if let Some(fd) = of_desktop.and_then(|it| it.parse().ok()) {
            // SAFETY: this only changes a flag of an open file.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        let (output, input) = io::pipe()?;
        let child = Command::new("/bin/screen")
            .args(["do", "--", &task])
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null())
            .stdout(input.try_clone()?)
            .stderr(input)
            .spawn()?;
        Ok(Self {
            task,
            settings: Desktop::read(),
            child,
            output: Some(output),
            rest: Vec::new(),
            steps: Vec::new(),
            answer: String::new(),
            has_failed: false,
            is_over: false,
        })
    }

    fn read(&mut self) {
        let mut bytes = [0; 4096];
        let len = match &mut self.output {
            Some(output) => output.read(&mut bytes).unwrap_or(0),
            None => return,
        };
        self.rest.extend_from_slice(&bytes[..len]);
        if len == 0 {
            self.output = None;
            self.has_failed = !self.child.wait().is_ok_and(|status| status.success());
            self.rest.push(b'\n');
        }
        while let Some(end) = self.rest.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=end).collect();
            self.take(String::from_utf8_lossy(&line).trim_end());
        }
    }

    fn take(&mut self, line: &str) {
        match step(line) {
            Some(step) => self.steps.push(step.into()),
            None if line.is_empty() => {}
            None => {
                if !self.answer.is_empty() {
                    self.answer.push('\n');
                }
                self.answer
                    .push_str(line.strip_prefix("screen: ").unwrap_or(line));
            }
        }
    }

    /// Paragraphs, and whether they matter less than the others.
    fn words(&self) -> Vec<(&str, bool)> {
        let first = self.steps.len().saturating_sub(MOST_STEPS);
        let steps = self.steps[first..].iter().map(|step| (&**step, true));
        let answer = (!self.answer.is_empty()).then_some((&*self.answer, false));
        steps.chain(answer).collect()
    }

    fn height(&self) -> i32 {
        let heights = self.words().into_iter();
        let heights = heights.map(|(words, _)| lines(words) as i32 * LINE + 6);
        56 + (lines(&self.task) as i32 - 1) * LINE + heights.sum::<i32>()
    }

    fn place(&self) -> Place {
        let px = |length| pixels(&self.settings, length);
        let is_below = self.settings.panels[0].side == Side::Top;
        Place {
            layer: Layer::Overlay,
            size: (px(WIDTH), px(self.height())),
            sides: [is_below, true, !is_below, false],
            margin: [px(GAP), px(GAP), px(GAP), 0],
            room: 0,
            keys: Keys::Never,
        }
    }
}

impl Program for Assistant {
    type Message = Message;

    fn view(&self, _: (i32, i32)) -> Element<Message> {
        let (sign, paint) = match (&self.output, self.has_failed) {
            (Some(_), _) => ("sparkles", Paint::Accent),
            (None, true) => ("triangle-alert", Paint::Danger),
            (None, false) => ("circle-check", Paint::Accent),
        };
        let mut words = vec![title(&*self.task).wrapped().wide()];
        for (paragraph, is_dim) in self.words() {
            let paint = if is_dim { Paint::Dim } else { Paint::Text };
            words.push(text(paragraph).wrapped().wide().paint(paint));
        }
        let label = match self.output {
            Some(_) => tr!("Stop"),
            None => tr!("Close"),
        };
        row([
            icon(sign, 22).paint(paint),
            column(words).gap(6).wide(),
            icon_button("x", Message::Close).label(label),
        ])
        .gap(12)
        .across(Align::Start)
        .wide()
        .height(Length::Fill)
        .padding(12, 14)
        .radius(12)
        .fill(Paint::Raised)
        .border(Paint::Border)
    }

    fn update(&mut self, message: Message, window: &mut Window) {
        match message {
            Message::News => self.read(),
            Message::Close => self.is_over = true,
        }
        window.set_place(&self.place());
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Message)> {
        let output = self.output.iter();
        output.map(|it| (it.as_fd(), Message::News)).collect()
    }

    fn settings(&mut self, settings: &Desktop, window: &mut Window) {
        self.settings = settings.clone();
        window.set_place(&self.place());
    }

    fn is_over(&self) -> bool {
        self.is_over
    }
}

impl Drop for Assistant {
    /// Nothing goes on that nobody can see. The desktop lets go of all keys when it ends.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn main() -> ExitCode {
    let task: Vec<String> = env::args().skip(1).collect();
    let task = task.join(" ");
    if task.trim().is_empty() {
        eprintln!("usage: assistant TASK");
        return ExitCode::from(2);
    }
    let result = Assistant::new(task)
        .map_err(|error| format!("/bin/screen: {error}").into())
        .and_then(|assistant| {
            let place = assistant.place();
            run_panel(assistant, |_| Window::new_panel("assistant", &place))
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain("assistant", &error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_told_from_answers() {
        let line = r#"3. {"do":"key","keys":"ctrl+s"}  Save it. {Now}  "#;
        assert_eq!(step(line.trim_end()), Some("Save it. {Now}"));
        assert_eq!(step(r#"12. {"do":"wait"}  "#), Some(r#""do":"wait""#));
        assert_eq!(step("The result is 3. {4}"), None);
        assert_eq!(step("done"), None);
    }

    #[test]
    fn long_texts_need_more_lines() {
        assert_eq!((lines("a"), lines(&"a".repeat(39))), (1, 2));
        assert_eq!(lines(&"a\n".repeat(100)), MOST_LINES);
    }
}
