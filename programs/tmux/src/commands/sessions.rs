//! Commands for sessions and clients.

use std::{collections::BTreeMap, path::Path, process::Command};

use ristux_programs::dates;

use super::{
    Context, Done, Flow, Given,
    targets::{Level, step},
};
use crate::{
    server::{ClientId, Kind, Prompt, Server, Session, SessionId, Then},
    words,
};

/// Names cannot have the letters that have a meaning in a target.
fn session_name(name: &str) -> Result<String, String> {
    let name = name.replace([':', '.'], "_").replace(char::is_control, "");
    match name.is_empty() {
        true => Err("invalid session: ".into()),
        false => Ok(name),
    }
}

/// A path as somebody in another directory means it.
pub fn path_from(context: &Context, path: &str) -> String {
    Path::new(&context.directory)
        .join(path)
        .to_string_lossy()
        .into_owned()
}

impl Server {
    fn session_called(&self, name: &str) -> Option<SessionId> {
        self.sessions
            .iter()
            .find(|(_, own)| own.name == name)
            .map(|(id, _)| *id)
    }

    /// Checks that a client can show something.
    fn check_client(&self, context: &Context, id: ClientId) -> Result<(), String> {
        let is_attached = self
            .clients
            .get(&id)
            .is_some_and(|client| client.session.is_some());
        if is_attached {
            return Ok(());
        }
        if context.is_inside {
            return Err("sessions should be nested with care, unset $TMUX to force".into());
        }
        match context.terminal {
            Some(_) => Ok(()),
            None => Err("open terminal failed: not a terminal".into()),
        }
    }

    pub fn new_session(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let name = given.get('s').map(session_name).transpose()?;
        let known = name.as_deref().and_then(|name| self.session_called(name));
        if given.get('t').is_some() {
            return Err("groups of sessions are not supported".into());
        }
        if let Some(session) = known {
            if !given.has('A') {
                return Err(format!("duplicate session: {}", name.unwrap_or_default()));
            }
            self.check_client(context, id)?;
            if given.has('D') {
                self.release_all(session, Some(id));
            }
            self.attach(id, session);
            return Ok(Flow::GoOn);
        }
        let is_shown = !given.has('d');
        if is_shown {
            self.check_client(context, id)?;
        }
        let own_size = self.clients.get(&id).map(|client| client.size);
        let usual = self.option("default-size", None, None);
        let usual = usual.split_once('x').and_then(|(columns, rows)| {
            Some((rows.parse::<usize>().ok()?, columns.parse::<usize>().ok()?))
        });
        let mut size = usual.unwrap_or((24, 80));
        if is_shown && let Some((rows, columns)) = own_size {
            size = (rows.saturating_sub(1), columns);
        }
        let of = |letter: char, own: Option<usize>| match given.get(letter) {
            Some("-") => Ok(own),
            _ => given.number(letter),
        };
        size.0 = of('y', own_size.map(|size| size.0))?
            .unwrap_or(size.0)
            .clamp(1, 1000);
        size.1 = of('x', own_size.map(|size| size.1))?
            .unwrap_or(size.1)
            .clamp(2, 1000);
        let directory = match given.get('c') {
            Some(path) => path_from(context, &self.show(path, self.current(context), None)),
            None => context.directory.clone(),
        };

        let session = self.next_id(Kind::Session);
        let name = name.unwrap_or_else(|| {
            let mut numbers = session..;
            let free = numbers.find(|number| self.session_called(&number.to_string()).is_none());
            free.unwrap_or(session).to_string()
        });
        let activity = self.tick();
        let index = self.number("base-index", None);
        self.sessions.insert(
            session,
            Session {
                name,
                windows: BTreeMap::new(),
                current: index,
                last: None,
                created: dates::now(),
                used_at: dates::now(),
                activity,
                directory: directory.clone(),
                environment: BTreeMap::new(),
                options: BTreeMap::new(),
                size,
            },
        );
        let window = given.get('n').map(str::to_owned);
        if let Err(message) = self.open_window(
            session,
            index,
            window,
            &given.words,
            &directory,
            &given.all('e'),
        ) {
            self.sessions.remove(&session);
            return Err(message);
        }
        if given.has('P') {
            let format = given.get('F').unwrap_or("#{session_name}:");
            let text = self.show(format, self.front(session), None);
            self.say(id, &text);
        }
        if is_shown {
            self.attach(id, session);
        }
        Ok(Flow::GoOn)
    }

    pub fn attach_session(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        self.check_client(context, id)?;
        if given.has('d') || given.has('x') {
            self.release_all(target.session, Some(id));
        }
        if given
            .get('t')
            .is_some_and(|wanted| wanted.contains([':', '.', '@', '%']))
        {
            self.show_window(target.window);
            if let Some(window) = self.windows.get_mut(&target.window) {
                window.select(target.pane);
            }
        }
        if let Some(client) = self.clients.get_mut(&id) {
            client.is_read_only = given.has('r');
        }
        self.attach(id, target.session);
        Ok(Flow::GoOn)
    }

    fn release_all(&mut self, session: SessionId, except: Option<ClientId>) {
        for client in self.clients_of(session) {
            if Some(client) != except {
                self.leave(client);
            }
        }
    }

    fn leave(&mut self, id: ClientId) {
        let session = self
            .clients
            .get(&id)
            .and_then(|client| self.sessions.get(&client.session?));
        let text = session.map(|session| format!("[detached (from session {})]", session.name));
        self.release(id, &text.unwrap_or_default());
    }

    pub fn detach_client(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        if let Some(wanted) = given.get('s') {
            let target = self.target(context, Some(wanted), Level::Session)?;
            self.release_all(target.session, None);
            return Ok(Flow::GoOn);
        }
        let client = self.target_client(context, id, given.get('t'))?;
        if given.has('a') {
            let others: Vec<_> = self
                .clients
                .iter()
                .filter(|(_, own)| own.session.is_some())
                .map(|(id, _)| *id)
                .collect();
            others
                .into_iter()
                .filter(|other| *other != client)
                .for_each(|other| self.leave(other));
        } else {
            self.leave(client);
        }
        Ok(Flow::GoOn)
    }

    pub fn has_session(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        self.target(context, given.get('t'), Level::Session)
            .map(|_| Flow::GoOn)
    }

    pub fn kill_session(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Session)?;
        if given.has('a') {
            let others: Vec<_> = self
                .sessions
                .keys()
                .copied()
                .filter(|id| *id != target.session)
                .collect();
            others.into_iter().for_each(|id| self.close_session(id));
        } else {
            self.close_session(target.session);
        }
        Ok(Flow::GoOn)
    }

    pub fn kill_server(&mut self, _: &Context, _: ClientId, _: &Given) -> Done {
        let all: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, own)| own.session.is_some())
            .map(|(id, _)| *id)
            .collect();
        all.into_iter()
            .for_each(|id| self.release(id, "[server exited]"));
        self.is_ending = true;
        Ok(Flow::GoOn)
    }

    pub fn rename_session(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Session)?;
        let name = given
            .words
            .first()
            .ok_or("command rename-session: too few arguments (need at least 1)")?;
        let name = session_name(name)?;
        if self
            .session_called(&name)
            .is_some_and(|other| other != target.session)
        {
            return Err(format!("duplicate session: {name}"));
        }
        if let Some(session) = self.sessions.get_mut(&target.session) {
            session.name = name;
        }
        Ok(Flow::GoOn)
    }

    pub fn list_sessions(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "#{session_name}: #{session_windows} windows (created \
            #{t:session_created})#{?session_attached, (attached),}";
        if self.sessions.is_empty() {
            return Err(format!("no server running on {}", self.path));
        }
        let mut sessions: Vec<_> = self
            .sessions
            .iter()
            .map(|(id, own)| (own.name.clone(), *id))
            .collect();
        sessions.sort();
        let targets = sessions
            .into_iter()
            .filter_map(|(_, id)| self.front(id))
            .collect();
        self.list(id, given, USUAL, targets)
    }

    pub fn list_clients(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "#{client_name}: #{session_name} [#{client_width}x#{client_height}]";
        let wanted = given
            .get('t')
            .map(|wanted| self.target(context, Some(wanted), Level::Session));
        let wanted = wanted.transpose()?.map(|target| target.session);
        let format = given.get('F').unwrap_or(USUAL);
        let shown = self.clients.iter().filter_map(|(id, client)| {
            let session = client
                .session
                .filter(|session| wanted.is_none_or(|wanted| wanted == *session))?;
            Some(self.show(format, self.front(session), Some(*id)))
        });
        let lines: Vec<_> = shown.collect();
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    pub fn switch_client(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let client = self.target_client(context, id, given.get('c'))?;
        let own = &self.clients[&client];
        let mut names: Vec<_> = self
            .sessions
            .iter()
            .map(|(id, own)| (own.name.clone(), *id))
            .collect();
        names.sort();
        let sessions: Vec<_> = names.into_iter().map(|(_, id)| id).collect();
        let by = |by: isize| step(&sessions, own.session?, by);
        let session = if given.has('l') {
            own.last_session
                .filter(|last| self.sessions.contains_key(last))
                .ok_or("can't find last session")?
        } else if given.has('n') {
            by(1).ok_or("can't find next session")?
        } else if given.has('p') {
            by(-1).ok_or("can't find previous session")?
        } else {
            let target = self.target(context, given.get('t'), Level::Pane)?;
            if given
                .get('t')
                .is_some_and(|wanted| wanted.contains([':', '.', '@', '%']))
            {
                self.show_window(target.window);
            }
            target.session
        };
        self.attach(client, session);
        Ok(Flow::GoOn)
    }

    pub fn refresh_client(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let client = self.target_client(context, id, given.get('t'))?;
        if let Some(client) = self.clients.get_mut(&client) {
            client.shown = None;
        }
        Ok(Flow::GoOn)
    }

    // Questions, and commands of the shell

    pub fn command_prompt(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let client = self.target_client(context, id, given.get('t'))?;
        let command = given.words.first().cloned();
        let front = self.clients[&client]
            .session
            .and_then(|session| self.front(session));
        let title = match (given.get('p'), &command) {
            (Some(title), _) => title.to_owned(),
            (None, None) => ":".to_owned(),
            (None, Some(command)) => format!("({})", command.split(' ').next().unwrap_or_default()),
        };
        let prompt = Prompt::Line {
            title: self.show(&title, front, None),
            text: self.show(given.get('I').unwrap_or(""), front, None),
            command: command.unwrap_or_else(|| "%%".to_owned()),
        };
        if let Some(client) = self.clients.get_mut(&client) {
            client.prompt = Some(prompt);
        }
        Ok(Flow::GoOn)
    }

    pub fn confirm_before(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let client = self.target_client(context, id, given.get('t'))?;
        let commands = match &given.words[..] {
            [] => return Err("command confirm-before: too few arguments (need at least 1)".into()),
            [text] => words::parse(text)?,
            all => vec![all.to_vec()],
        };
        let front = self.clients[&client]
            .session
            .and_then(|session| self.front(session));
        let text = match given.get('p') {
            Some(text) => self.show(text, front, None),
            None => format!("Confirm '{}'? (y/n)", given.words.join(" ")),
        };
        if let Some(client) = self.clients.get_mut(&client) {
            client.prompt = Some(Prompt::Confirm(text, commands));
        }
        Ok(Flow::GoOn)
    }

    /// A command of the shell that finds this server.
    fn shell_command(&self, context: &Context, text: &str, directory: Option<&str>) -> Command {
        let target = self.current(context);
        let shell = target.map_or_else(|| "/bin/sh".into(), |target| self.shell(target.session));
        let mut program = Command::new(shell);
        program.args(["-c", &self.show(text, target, None)]);
        program.env("TMUX", format!("{},{},0", self.path, std::process::id()));
        if let Some(target) = target {
            program.env("TMUX_PANE", format!("%{}", target.pane));
        }
        let directory = directory.map_or_else(
            || context.directory.clone(),
            |path| path_from(context, path),
        );
        if Path::new(&directory).is_dir() {
            program.current_dir(directory);
        }
        program
    }

    pub fn run_shell(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let Some(text) = given.words.first() else {
            return Ok(Flow::GoOn);
        };
        if given.has('C') {
            let commands = words::parse(text)?;
            self.put_first(context, id, commands);
            return Ok(Flow::GoOn);
        }
        let program = self.shell_command(context, text, given.get('c'));
        let is_waiting = !given.has('b') && self.clients.contains_key(&id);
        self.run_program(program, is_waiting.then_some(id), Then::Show);
        Ok(if is_waiting { Flow::Wait } else { Flow::GoOn })
    }

    /// Lets a client run these before the rest.
    fn put_first(&mut self, context: &Context, id: ClientId, commands: Vec<Vec<String>>) {
        match self.clients.get_mut(&id) {
            Some(client) => commands
                .into_iter()
                .rev()
                .for_each(|command| client.rest.push_front(command)),
            None => self.run_all(context, id, commands),
        }
    }

    pub fn if_shell(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let [condition, one, rest @ ..] = &given.words[..] else {
            return Err("command if-shell: too few arguments (need at least 2)".into());
        };
        let one = words::parse(one)?;
        let other = rest
            .first()
            .map(|other| words::parse(other))
            .transpose()?
            .unwrap_or_default();
        if given.has('F') {
            let target = self.target(context, given.get('t'), Level::Pane).ok();
            let is_so = !matches!(&*self.show(condition, target, None), "" | "0");
            self.put_first(context, id, if is_so { one } else { other });
            return Ok(Flow::GoOn);
        }
        let program = self.shell_command(context, condition, None);
        let is_waiting = !given.has('b') && self.clients.contains_key(&id);
        self.run_program(program, is_waiting.then_some(id), Then::Choose(one, other));
        Ok(if is_waiting { Flow::Wait } else { Flow::GoOn })
    }

    pub fn wait_for(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        let name = given
            .words
            .first()
            .ok_or("command wait-for: too few arguments (need at least 1)")?;
        if given.has('L') || given.has('U') {
            return Err("locks are not supported".into());
        }
        if !given.has('S') {
            // Somebody may have been faster.
            if self.signals.remove(name) {
                return Ok(Flow::GoOn);
            }
            self.waiting.push((name.clone(), id));
            return Ok(Flow::Wait);
        }
        let (woken, others): (Vec<_>, _) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|(wanted, _)| wanted == name);
        self.waiting = others;
        if woken.is_empty() {
            self.signals.insert(name.clone());
        }
        woken.into_iter().for_each(|(_, id)| self.go_on(id));
        Ok(Flow::GoOn)
    }
}
