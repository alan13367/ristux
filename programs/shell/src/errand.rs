//! Commands that change what belongs to the whole computer. The programs of the desktop have no
//! rights of their own: `sudo` runs each command after the user typed their password, so all of
//! it can be done in a terminal as well.

use ristux_language::tr;
use std::{
    io::{BufReader, Read, Write},
    process::{Command, Stdio},
    sync::mpsc::channel,
    thread,
};

/// A command, and what it reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Step {
    pub words: Vec<String>,
    /// Passwords go here and not into the words, which everybody can see.
    pub input: String,
}

impl Step {
    pub fn new<const N: usize>(words: [&str; N]) -> Self {
        Self {
            words: words.map(String::from).into(),
            input: String::new(),
        }
    }

    pub fn with(mut self, input: String) -> Self {
        self.input = input;
        self
    }
}

/// Something to do, for which the user is asked first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Change {
    pub title: String,
    pub steps: Vec<Step>,
    /// The user may do this alone.
    pub is_own: bool,
    /// What the last command says at its end is worth reading.
    pub has_answer: bool,
    /// What will be lost.
    pub warning: Option<String>,
    /// What has to be typed first, such as the name of a disk, when nothing can bring back what
    /// was there.
    pub proof: Option<String>,
}

impl Change {
    pub fn new(title: impl Into<String>, steps: impl Into<Vec<Step>>) -> Self {
        Self {
            title: title.into(),
            steps: steps.into(),
            is_own: false,
            has_answer: false,
            warning: None,
            proof: None,
        }
    }

    /// Something that the user may do without a password.
    pub fn own(mut self) -> Self {
        self.is_own = true;
        self
    }

    pub fn warning(mut self, warning: impl Into<String>) -> Self {
        self.warning = Some(warning.into());
        self
    }

    pub fn proof(mut self, proof: impl Into<String>) -> Self {
        self.proof = Some(proof.into());
        self
    }

    pub fn with_answer(mut self) -> Self {
        self.has_answer = true;
        self
    }

    /// The commands, as somebody would type them.
    pub fn commands(&self) -> String {
        let lines = self.steps.iter().map(|step| step.words.join(" "));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// Does everything until something goes wrong. Tells every line that a command says.
    pub fn run(&self, password: Option<&str>, tell: &mut dyn FnMut(&str)) -> Result<(), String> {
        let password = password.map(|password| format!("{password}\n"));
        if let Some(password) = password.as_ref().filter(|_| !self.is_own) {
            // Before a wrong one takes the input of a command for the next try.
            let words = ["-S", "-p", "", "-v"].map(String::from);
            run("/bin/sudo", &words, password, &mut |_| {}).map_err(|problem| {
                match problem.contains("incorrect password") {
                    true => String::from(tr!("This is not your password.")),
                    false => problem,
                }
            })?;
        }
        for step in &self.steps {
            if self.is_own {
                run(&step.words[0], &step.words[1..], &step.input, tell)?;
                continue;
            }
            let mut words: Vec<String> = match password {
                Some(_) => ["-S", "-p", "", "--"].map(String::from).into(),
                None => ["-n", "--"].map(String::from).into(),
            };
            words.extend(step.words.iter().cloned());
            let input = format!("{}{}", password.as_deref().unwrap_or(""), step.input);
            run("/bin/sudo", &words, &input, tell)?;
        }
        Ok(())
    }
}

/// Whether `sudo` asks for a password. It does not ask root, or somebody who has none.
pub fn needs_password() -> bool {
    run(
        "/bin/sudo",
        &["-n", "true"].map(String::from),
        "",
        &mut |_| {},
    )
    .is_err()
}

/// Reads what a program says, line by line. Those about progress write over the same line again.
fn lines(from: impl Read, mut each: impl FnMut(&str)) {
    let mut line = Vec::new();
    for byte in BufReader::new(from).bytes().map_while(Result::ok).chain([b'\n']) {
        if !matches!(byte, b'\n' | b'\r') {
            line.push(byte);
            continue;
        }
        let text = String::from_utf8_lossy(&line).trim().to_owned();
        if !text.is_empty() {
            each(&text);
        }
        line.clear();
    }
}

fn run(
    program: &str,
    words: &[String],
    input: &str,
    tell: &mut dyn FnMut(&str),
) -> Result<(), String> {
    const MOST_ERRORS: usize = 20;
    let failed = |error: std::io::Error| format!("{program}: {error}");
    let mut child = Command::new(program)
        .args(words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let (sender, said) = channel();
    if let Some(output) = output {
        let sender = sender.clone();
        thread::spawn(move || lines(output, |line| _ = sender.send((false, line.to_owned()))));
    }
    if let Some(errors) = errors {
        thread::spawn(move || lines(errors, |line| _ = sender.send((true, line.to_owned()))));
    }
    if let Some(mut pipe) = child.stdin.take() {
        // It is not a mistake of ours when a program ends before it has read everything.
        let _ = pipe.write_all(input.as_bytes());
    }
    let (mut last, mut problems) = (String::new(), Vec::new());
    for (is_error, line) in said {
        tell(&line);
        match is_error {
            true if problems.len() < MOST_ERRORS => problems.push(line),
            true => {}
            false => last = line,
        }
    }
    let status = child.wait().map_err(failed)?;
    if status.success() {
        return Ok(());
    }
    Err(match problems.is_empty() {
        true if last.is_empty() => tr!("{} ended with {}", program, status),
        true => last,
        false => problems.join("\n"),
    })
}

/// What a command that everybody may use says, or nothing if it fails.
pub fn output(words: &[&str]) -> String {
    let result = Command::new(words[0])
        .args(&words[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let bytes = result.map(|output| output.stdout).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_programs_say_is_heard() {
        let say = |script: &str| {
            let mut heard = Vec::new();
            let words = ["-c", script].map(String::from);
            let result = run("/bin/sh", &words, "typed\n", &mut |line| heard.push(line.to_owned()));
            (result, heard)
        };
        let (result, heard) = say("printf '1 of 2\\r2 of 2\\n\\n'; cat");
        assert_eq!(result, Ok(()));
        assert_eq!(heard, ["1 of 2", "2 of 2", "typed"]);
        let (result, _) = say("echo fine; echo broken >&2; exit 3");
        assert_eq!(result, Err("broken".into()));
        let (result, _) = say("echo only this; exit 3");
        assert_eq!(result, Err("only this".into()));
        assert!(run("/no/such/program", &[], "", &mut |_| {}).is_err());
    }
}
