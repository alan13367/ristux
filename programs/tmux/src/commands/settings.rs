//! Commands for options, keys, and the environment.

use std::{collections::BTreeMap, fs};

use super::{
    Context, Done, Flow, Given,
    sessions::path_from,
    targets::{Level, Target},
};
use crate::{
    keys, options,
    server::{ClientId, Server},
    words,
};

/// A word as it has to be written in a configuration.
fn quoted(word: &str) -> String {
    let is_plain = |letter: char| letter.is_alphanumeric() || "-_=./:%+@,~!".contains(letter);
    if !word.is_empty() && word.chars().all(is_plain) {
        return word.to_owned();
    }
    let mut text = String::from("\"");
    for letter in word.chars() {
        if matches!(letter, '"' | '\\' | '$') {
            text.push('\\');
        }
        text.push(letter);
    }
    text + "\""
}

impl Server {
    /// The options that a command is about. Without `-g`, they belong to a session or a window.
    fn options_for(
        &mut self,
        given: &Given,
        name: &str,
        target: Option<Target>,
    ) -> Result<&mut BTreeMap<String, String>, String> {
        if given.has('g') || given.has('s') {
            return Ok(&mut self.options);
        }
        let target = target.ok_or("no current session")?;
        let of_window = given.has('w') || given.has('p') || options::is_of_window(name);
        let own = match of_window {
            true => self
                .windows
                .get_mut(&target.window)
                .map(|window| &mut window.options),
            false => self
                .sessions
                .get_mut(&target.session)
                .map(|session| &mut session.options),
        };
        own.ok_or_else(|| "no current session".into())
    }

    pub fn set_option(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let name = given
            .words
            .first()
            .ok_or("command set-option: too few arguments (need at least 1)")?;
        // Some options are lists, of which only the whole is known here.
        let name = name.split('[').next().unwrap_or_default();
        if !options::is_known(name) {
            return if given.has('q') {
                Ok(Flow::GoOn)
            } else {
                Err(format!("invalid option: {name}"))
            };
        }
        let target = match given.get('t') {
            Some(wanted) => Some(self.target(context, Some(wanted), Level::Pane)?),
            None => self.current(context),
        };
        let before = self.option(
            name,
            target.map(|target| target.session),
            target.map(|target| target.window),
        );
        let usual = options::usual().remove(name);
        let value = match given.words.get(1) {
            Some(value) if given.has('F') => Some(self.show(value, target, None)),
            Some(value) => Some(value.clone()),
            None => None,
        };
        let is_global = given.has('g') || given.has('s');
        let options = self.options_for(given, name, target)?;
        if given.has('u') || given.has('U') {
            match usual.filter(|_| is_global) {
                Some(usual) => options.insert(name.to_owned(), usual),
                None => options.remove(name),
            };
        } else {
            if given.has('o') && options.contains_key(name) {
                return Err(format!("already set: {name}"));
            }
            let is_switch = usual
                .as_deref()
                .is_some_and(|usual| usual == "on" || usual == "off");
            let is_number = usual
                .as_deref()
                .is_some_and(|usual| usual.parse::<usize>().is_ok());
            let value = match value {
                Some(value) if is_switch => match value.as_str() {
                    "1" | "yes" => "on".to_owned(),
                    "0" | "no" => "off".to_owned(),
                    _ => value,
                },
                Some(value) => value,
                // Without a value, a switch changes.
                None if is_switch => if before == "on" { "off" } else { "on" }.to_owned(),
                None => return Err("empty value".into()),
            };
            if is_number && value.parse::<usize>().is_err() {
                return Err(format!("value is invalid: {value}"));
            }
            if name == "prefix" && keys::bytes(&value, false).is_none() && value != "None" {
                return Err(format!("bad key: {value}"));
            }
            let own = options.entry(name.to_owned()).or_default();
            if given.has('a') {
                own.push_str(&value);
            } else {
                *own = value;
            }
        }
        if name == "status" {
            let sessions: Vec<_> = self.sessions.keys().copied().collect();
            sessions.into_iter().for_each(|session| self.fit(session));
        }
        Ok(Flow::GoOn)
    }

    pub fn show_options(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let target = match given.get('t') {
            Some(wanted) => Some(self.target(context, Some(wanted), Level::Pane)?),
            None => self.current(context),
        };
        let line = |name: &str, value: &str| match given.has('v') {
            true => value.to_owned(),
            false => format!("{name} {}", quoted(value)),
        };
        let wanted = given.words.first().map(String::as_str);
        if let Some(name) = wanted
            && !options::is_known(name)
        {
            return if given.has('q') {
                Ok(Flow::GoOn)
            } else {
                Err(format!("invalid option: {name}"))
            };
        }
        let has_all = given.has('A');
        let of_window = given.has('w') || given.has('p');
        let options = self
            .options_for(given, wanted.unwrap_or(""), target)?
            .clone();
        let lines: Vec<_> = match wanted {
            Some(name) => {
                let own = options.get(name).cloned();
                let all = self.option(
                    name,
                    target.map(|target| target.session),
                    target.map(|target| target.window),
                );
                let value = own.or_else(|| has_all.then_some(all));
                value.iter().map(|value| line(name, value)).collect()
            }
            None => options
                .iter()
                .filter(|(name, _)| !given.has('g') || options::is_of_window(name) == of_window)
                .map(|(name, value)| line(name, value))
                .collect(),
        };
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    // Keys

    /// Whether keys of this table come after the prefix.
    fn has_prefix(given: &Given) -> Result<bool, String> {
        match given.get('T') {
            _ if given.has('n') => Ok(false),
            None | Some("prefix") => Ok(true),
            Some("root") => Ok(false),
            Some(name) => Err(format!("table {name} doesn't exist")),
        }
    }

    pub fn bind_key(&mut self, _: &Context, _: ClientId, given: &Given) -> Done {
        let (key, command) = given
            .words
            .split_first()
            .ok_or("command bind-key: too few arguments (need at least 1)")?;
        if keys::bytes(key, false).is_none() {
            return Err(format!("unknown key: {key}"));
        }
        // Keys for looking back and copying are fixed, but configurations often have some.
        if given
            .get('T')
            .is_some_and(|name| name.starts_with("copy-mode"))
        {
            return Ok(Flow::GoOn);
        }
        let has_prefix = Self::has_prefix(given)?;
        let commands = match command {
            [text] => words::parse(text)?,
            _ => command
                .split(|word| word == ";")
                .map(<[String]>::to_vec)
                .collect(),
        };
        if let Some(name) = commands
            .iter()
            .filter_map(|command| command.first())
            .find(|name| super::find(name).is_err())
        {
            return Err(format!("unknown command: {name}"));
        }
        self.bindings
            .insert((has_prefix, keys::normal(key)), commands);
        Ok(Flow::GoOn)
    }

    pub fn unbind_key(&mut self, _: &Context, _: ClientId, given: &Given) -> Done {
        if given
            .get('T')
            .is_some_and(|name| name.starts_with("copy-mode"))
        {
            return Ok(Flow::GoOn);
        }
        let has_prefix = Self::has_prefix(given)?;
        if given.has('a') {
            self.bindings.retain(|(own, _), _| *own != has_prefix);
            return Ok(Flow::GoOn);
        }
        let key = given.words.first().ok_or("missing key")?;
        if keys::bytes(key, false).is_none() && !given.has('q') {
            return Err(format!("unknown key: {key}"));
        }
        self.bindings.remove(&(has_prefix, keys::normal(key)));
        Ok(Flow::GoOn)
    }

    pub fn list_keys(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        let wanted = given
            .get('T')
            .map(|_| Self::has_prefix(given))
            .transpose()?;
        let key = given.words.first().map(|key| keys::normal(key));
        let shown = self.bindings.iter().filter(|((has_prefix, own), _)| {
            wanted.is_none_or(|wanted| wanted == *has_prefix)
                && key.as_ref().is_none_or(|key| key == own)
        });
        let lines = shown.map(|((has_prefix, key), commands)| {
            let table = if *has_prefix { "prefix" } else { "root" };
            let command = |words: &Vec<String>| {
                words
                    .iter()
                    .map(|word| quoted(word))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let commands: Vec<_> = commands.iter().map(command).collect();
            let key = if key.chars().all(char::is_alphanumeric) || key.len() > 1 {
                key.clone()
            } else {
                format!("\\{key}")
            };
            format!("bind-key -T {table:<6} {key:<8} {}", commands.join(" \\; "))
        });
        let lines: Vec<_> = lines.collect();
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    // What programs find in their environment

    fn environment_for(
        &mut self,
        context: &Context,
        given: &Given,
    ) -> Result<&mut BTreeMap<String, String>, String> {
        if given.has('g') {
            return Ok(&mut self.environment);
        }
        let target = self.target(context, given.get('t'), Level::Session)?;
        let session = self.sessions.get_mut(&target.session);
        session
            .map(|session| &mut session.environment)
            .ok_or_else(|| "no current session".into())
    }

    pub fn set_environment(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let name = given
            .words
            .first()
            .ok_or("command set-environment: too few arguments (need at least 1)")?;
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err("variable name contains =".into());
        }
        let is_removed = given.has('u') || given.has('r');
        let value = given.words.get(1).filter(|value| !value.contains('\0'));
        let environment = self.environment_for(context, given)?;
        match value {
            _ if is_removed => drop(environment.remove(name)),
            Some(value) => drop(environment.insert(name.clone(), value.clone())),
            None => return Err("no value specified".into()),
        }
        Ok(Flow::GoOn)
    }

    pub fn show_environment(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let environment = self.environment_for(context, given)?;
        let lines: Vec<_> = match given.words.first() {
            Some(name) => {
                let value = environment
                    .get(name)
                    .ok_or_else(|| format!("unknown variable: {name}"))?;
                vec![format!("{name}={value}")]
            }
            None => environment
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect(),
        };
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    // Configurations

    pub fn source_file(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        if given.words.is_empty() {
            return Err("command source-file: too few arguments (need at least 1)".into());
        }
        for path in &given.words {
            if path == "-" {
                let text = context.input.clone();
                self.run_text(context, id, "-", &text);
                continue;
            }
            // Keys can say `~`, which no shell has seen.
            let home = self.environment.get("HOME").cloned().unwrap_or_default();
            let path = match path.strip_prefix("~/") {
                Some(rest) => format!("{home}/{rest}"),
                None => path_from(context, path),
            };
            match fs::read_to_string(&path) {
                Ok(text) => self.run_text(context, id, &path, &text),
                Err(_) if given.has('q') => {}
                Err(err) => return Err(format!("{}: {path}", ristux_programs::describe(&err))),
            }
        }
        let mistakes = std::mem::take(&mut self.mistakes);
        if self.clients.contains_key(&id) {
            mistakes
                .iter()
                .for_each(|mistake| self.complain(id, mistake));
        } else {
            self.mistakes = mistakes;
        }
        Ok(Flow::GoOn)
    }

    /// Runs the commands of a configuration. Mistakes are kept for the next client.
    pub fn run_text(&mut self, context: &Context, id: ClientId, name: &str, text: &str) {
        /// A configuration that reads itself has to end some time.
        const DEEPEST: usize = 20;
        if self.depth == DEEPEST {
            self.mistakes.push(format!("too many nested files: {name}"));
            return;
        }
        self.depth += 1;
        match words::parse(text) {
            Ok(commands) => {
                let before = self.mistakes.len();
                self.run_all(context, id, commands);
                for mistake in &mut self.mistakes[before..] {
                    if !mistake.starts_with('/') {
                        *mistake = format!("{name}: {mistake}");
                    }
                }
            }
            Err(message) => self.mistakes.push(format!("{name}: {message}")),
        }
        self.depth -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_quoted() {
        assert_eq!(quoted("new-window"), "new-window");
        assert_eq!(quoted("a \"b\" $c"), "\"a \\\"b\\\" \\$c\"");
        assert_eq!(quoted(""), "\"\"");
        assert_eq!(words::parse(&quoted("x \\ # ;")).unwrap(), [["x \\ # ;"]]);
    }
}
