//! Texts that were copied.

use std::{
    fs::{self, File},
    io::{Read, Write},
};

use super::{Context, Done, Flow, Given, sessions::path_from, targets::Level};
use crate::server::{ClientId, Server};

fn read(path: &str) -> Result<Vec<u8>, String> {
    let problem = |err| format!("{}: {path}", ristux_programs::describe(&err));
    // Others could let everybody wait for ever.
    if !fs::metadata(path).map_err(problem)?.is_file() {
        return Err(format!("not a regular file: {path}"));
    }
    let mut data = Vec::new();
    File::open(path)
        .and_then(|mut file| file.read_to_end(&mut data))
        .map_err(problem)?;
    Ok(data)
}

impl Server {
    /// Puts a text in front of the others, or in place of the one with this name.
    pub fn add_buffer(&mut self, name: Option<&str>, data: Vec<u8>) {
        if let Some(name) = name {
            match self.buffers.iter_mut().find(|(own, _)| own == name) {
                Some((_, own)) => *own = data,
                None => self.buffers.insert(0, (name.to_owned(), data)),
            }
            return;
        }
        let name = format!("buffer{}", self.count_buffer());
        self.buffers.insert(0, (name, data));
        let most = self.number("buffer-limit", None).max(1);
        // Only those without a name of their own are forgotten.
        let is_ours = |name: &str| {
            name.strip_prefix("buffer")
                .is_some_and(|rest| rest.parse::<usize>().is_ok())
        };
        while self
            .buffers
            .iter()
            .filter(|(name, _)| is_ours(name))
            .count()
            > most
        {
            let oldest = self.buffers.iter().rposition(|(name, _)| is_ours(name));
            oldest.map(|at| self.buffers.remove(at));
        }
    }

    fn buffer(&self, name: Option<&str>) -> Result<usize, String> {
        match name {
            Some(name) => {
                let found = self.buffers.iter().position(|(own, _)| own == name);
                found.ok_or_else(|| format!("no buffer {name}"))
            }
            None if self.buffers.is_empty() => Err("no buffers".into()),
            None => Ok(0),
        }
    }

    pub fn set_buffer(&mut self, _: &Context, _: ClientId, given: &Given) -> Done {
        if let Some(name) = given.get('n') {
            let at = self.buffer(given.get('b'))?;
            self.buffers[at].0 = name.to_owned();
            return Ok(Flow::GoOn);
        }
        let text = given.words.first().ok_or("no data specified")?;
        if given.has('a')
            && let Ok(at) = self.buffer(given.get('b'))
        {
            self.buffers[at].1.extend(text.as_bytes());
            return Ok(Flow::GoOn);
        }
        self.add_buffer(given.get('b'), text.clone().into_bytes());
        Ok(Flow::GoOn)
    }

    pub fn load_buffer(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let path = given
            .words
            .first()
            .ok_or("command load-buffer: too few arguments (need at least 1)")?;
        let data = match path.as_str() {
            "-" => context.input.clone().into_bytes(),
            path => read(&path_from(context, path))?,
        };
        if !data.is_empty() {
            self.add_buffer(given.get('b'), data);
        }
        Ok(Flow::GoOn)
    }

    pub fn save_buffer(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let path = given
            .words
            .first()
            .ok_or("command save-buffer: too few arguments (need at least 1)")?;
        let at = self.buffer(given.get('b'))?;
        if path == "-" {
            return self.show_buffer(context, id, given);
        }
        let path = path_from(context, path);
        let file = match given.has('a') {
            true => File::options().append(true).create(true).open(&path),
            false => File::create(&path),
        };
        let result = file.and_then(|mut file| file.write_all(&self.buffers[at].1));
        result.map_err(|err| format!("{}: {path}", ristux_programs::describe(&err)))?;
        Ok(Flow::GoOn)
    }

    pub fn show_buffer(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        let at = self.buffer(given.get('b'))?;
        let data = self.buffers[at].1.clone();
        match self.clients.get_mut(&id) {
            // Without a line end that is not there
            Some(client) if client.session.is_none() => client.send(b'o', &data),
            _ => self.say(id, &format!("{}\n", String::from_utf8_lossy(&data))),
        }
        Ok(Flow::GoOn)
    }

    pub fn delete_buffer(&mut self, _: &Context, _: ClientId, given: &Given) -> Done {
        let at = self.buffer(given.get('b'))?;
        self.buffers.remove(at);
        Ok(Flow::GoOn)
    }

    pub fn list_buffers(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "#{buffer_name}: #{buffer_size} bytes: \"#{buffer_sample}\"";
        let format = given.get('F').unwrap_or(USUAL);
        let lines = self.buffers.iter().map(|(name, data)| {
            let sample = String::from_utf8_lossy(&data[..data.len().min(200)]).into_owned();
            let sample: String = sample.escape_default().take(50).collect();
            crate::formats::expand(format, &|wanted| match wanted {
                "buffer_name" => Some(name.clone()),
                "buffer_size" => Some(data.len().to_string()),
                "buffer_sample" => Some(sample.clone()),
                _ => None,
            })
        });
        let lines: Vec<_> = lines.collect();
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    pub fn paste_buffer(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        // Nothing to paste is no mistake, unless a name was given.
        let at = match self.buffer(given.get('b')) {
            Ok(at) => at,
            Err(_) if given.get('b').is_none() => return Ok(Flow::GoOn),
            Err(message) => return Err(message),
        };
        let data = &self.buffers[at].1;
        let separator = given
            .get('s')
            .unwrap_or(if given.has('r') { "\n" } else { "\r" });
        let mut text = Vec::new();
        for (at, line) in data.split(|byte| *byte == b'\n').enumerate() {
            if at > 0 {
                text.extend(separator.as_bytes());
            }
            text.extend(line);
        }
        if let Some(pane) = self.panes.get_mut(&target.pane) {
            let is_marked = given.has('p') && pane.terminal.modes.marks_pasting;
            if is_marked {
                // The end of the marks inside would let the rest be keys.
                let inner = String::from_utf8_lossy(&text).replace('\x1b', "");
                text = format!("\x1b[200~{inner}\x1b[201~").into_bytes();
            }
            pane.shell.type_text(&text);
        }
        if given.has('d') {
            self.buffers.remove(at);
        }
        Ok(Flow::GoOn)
    }
}
