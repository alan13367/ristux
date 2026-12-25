//! Commands for panes: what they show, what is typed in them, and where they are.

use ristux_terminal::{Cell, GOES_ON};

use super::{Context, Done, Flow, Given, sessions::path_from, targets::Level};
use crate::{
    draw, keys,
    layout::{self, Node, Side},
    server::{ClientId, Kind, Server, Window},
};

const SIDES: [(char, Side); 4] = [
    ('L', Side::Left),
    ('R', Side::Right),
    ('U', Side::Up),
    ('D', Side::Down),
];

/// A number, or a part of a length such as `30%`.
fn length(text: &str, whole: usize) -> Result<usize, String> {
    let number = |text: &str| {
        text.parse::<usize>()
            .map_err(|_| format!("size invalid: {text}"))
    };
    match text.strip_suffix('%') {
        Some(part) => Ok(whole * number(part)?.min(100) / 100),
        None => number(text),
    }
}

/// The letters of what a program shows, as `send-keys -l` and others need them.
fn text_with_ends(
    lines: &[Vec<Cell>],
    has_styles: bool,
    joins: bool,
    keeps_spaces: bool,
) -> String {
    let mut text = String::new();
    for (at, line) in lines.iter().enumerate() {
        let goes_on = joins && line.last().is_some_and(|cell| cell.has(GOES_ON));
        let end = match keeps_spaces || goes_on {
            true => line.len(),
            false => line
                .iter()
                .rposition(|cell| cell.character != ' ')
                .map_or(0, |last| last + 1),
        };
        text += &draw::text_of(&line[..end], has_styles);
        if !goes_on || at + 1 == lines.len() {
            text.push('\n');
        }
    }
    text
}

impl Server {
    pub fn list_panes(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "#{pane_index}: [#{pane_width}x#{pane_height}] [history \
            #{history_size}/#{history_limit}, #{history_bytes} bytes] #{pane_id}#{?pane_active, (active),}\
            #{?pane_dead, (dead),}";
        let (windows, before): (Vec<_>, _) = if given.has('a') {
            let all = self
                .sessions
                .values()
                .flat_map(|session| session.windows.values());
            (all.copied().collect(), "#{session_name}:#{window_index}.")
        } else if given.has('s') {
            let session = self
                .target(context, given.get('t'), Level::Session)?
                .session;
            (
                self.sessions[&session].windows.values().copied().collect(),
                "#{window_index}.",
            )
        } else {
            (
                vec![self.target(context, given.get('t'), Level::Window)?.window],
                "",
            )
        };
        let panes = windows
            .iter()
            .flat_map(|id| self.windows[id].layout.panes());
        let targets = panes.filter_map(|pane| self.of_pane(pane)).collect();
        self.list(id, given, &format!("{before}{USUAL}"), targets)
    }

    pub fn split_window(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        if given.has('I') || given.has('f') {
            return Err("-I and -f are not supported".into());
        }
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let is_side_by_side = given.has('h');
        let window = &self.windows[&target.window];
        let mut places = Vec::new();
        window.layout.clone().place(window.area(), &mut places);
        let Some((_, area)) = places.into_iter().find(|(pane, _)| *pane == target.pane) else {
            return Err("can't find pane".into());
        };
        let whole = if is_side_by_side {
            area.columns
        } else {
            area.rows
        };
        if whole < 3 {
            return Err("no space for new pane".into());
        }
        let wanted = match (given.get('l'), given.get('p')) {
            (Some(size), _) => length(size, whole)?,
            (None, Some(part)) => length(&format!("{part}%"), whole)?,
            _ => (whole + 1) / 2 - 1,
        };
        let new = wanted.clamp(1, whole - 2);
        let size = if is_side_by_side {
            (area.rows, new)
        } else {
            (new, area.columns)
        };
        let directory = match given.get('c') {
            Some(path) => path_from(context, &self.show(path, Some(target), None)),
            None if self
                .clients
                .get(&id)
                .is_some_and(|client| client.session.is_none()) =>
            {
                context.directory.clone()
            }
            None => self.sessions[&target.session].directory.clone(),
        };
        let pane = self.start(
            target.session,
            &given.words,
            &directory,
            &given.all('e'),
            size,
        )?;
        if let Some(window) = self.windows.get_mut(&target.window) {
            window.is_zoomed = false;
            window.layout.place(window.area(), &mut Vec::new());
            let sizes = [whole - 1 - new, new];
            window
                .layout
                .split(target.pane, pane, is_side_by_side, given.has('b'), sizes);
            if !given.has('d') {
                window.select(pane);
            }
        }
        self.arrange(target.window);
        self.tell_new(
            id,
            given,
            "#{session_name}:#{window_index}.#{pane_index}",
            self.of_pane(pane),
        );
        Ok(Flow::GoOn)
    }

    pub fn kill_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        if given.has('a') {
            let panes = self.windows[&target.window].layout.panes();
            panes
                .into_iter()
                .filter(|pane| *pane != target.pane)
                .for_each(|pane| self.close_pane(pane));
        } else {
            self.close_pane(target.pane);
        }
        Ok(Flow::GoOn)
    }

    pub fn respawn_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let pane = &self.panes[&target.pane];
        if pane.dead.is_none() && !given.has('k') {
            let name = self.show(
                "#{session_name}:#{window_index}.#{pane_index}",
                Some(target),
                None,
            );
            return Err(format!("respawn pane failed: pane {name} still active"));
        }
        let size = (pane.terminal.rows, pane.terminal.columns);
        let command = match (&given.words[..], pane.start_command.as_str()) {
            ([], "") => Vec::new(),
            ([], before) => vec![before.to_owned()],
            (words, _) => words.to_vec(),
        };
        let directory = given.get('c').map(|path| path_from(context, path));
        let directory =
            directory.unwrap_or_else(|| self.sessions[&target.session].directory.clone());
        let mut extra = given.all('e');
        extra.push(format!("TMUX_PANE=%{}", target.pane));
        let new = self.start(target.session, &command, &directory, &extra, size)?;
        // It keeps its number.
        if let Some(pane) = self.panes.remove(&new) {
            self.panes.insert(target.pane, pane);
        }
        Ok(Flow::GoOn)
    }

    // What is typed

    pub fn send_keys(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let Some(pane) = self.panes.get_mut(&target.pane) else {
            return Ok(Flow::GoOn);
        };
        if given.has('X') {
            if given.words.first().is_some_and(|word| word == "cancel") {
                pane.scroll = None;
                return Ok(Flow::GoOn);
            }
            return Err("not in a mode that has this command".into());
        }
        if given.has('R') {
            draw::feed(&mut pane.terminal, &mut Default::default(), b"\x1bc");
        }
        let has_application_keys = pane.terminal.modes.has_application_keys;
        let mut bytes = Vec::new();
        for word in &given.words {
            if given.has('H') {
                let number = u8::from_str_radix(word.trim_start_matches("0x"), 16);
                bytes.push(number.map_err(|_| format!("invalid key: {word}"))?);
                continue;
            }
            match keys::bytes(word, has_application_keys).filter(|_| !given.has('l')) {
                Some(key) => bytes.extend(key),
                None => bytes.extend(word.as_bytes()),
            }
        }
        let times = given.number('N')?.unwrap_or(1).min(10_000);
        pane.shell.type_text(&bytes.repeat(times));
        Ok(Flow::GoOn)
    }

    pub fn send_prefix(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let prefix = self.option("prefix", Some(target.session), None);
        if let Some(pane) = self.panes.get_mut(&target.pane) {
            pane.shell
                .type_text(&keys::bytes(&prefix, false).unwrap_or_default());
        }
        Ok(Flow::GoOn)
    }

    // What is shown

    pub fn capture_pane(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        // What the program has just written belongs to it, too.
        self.read_all(target.pane);
        let Some(pane) = self.panes.get(&target.pane) else {
            return Ok(Flow::GoOn);
        };
        let terminal = &pane.terminal;
        if given.has('a') && !terminal.is_alternate() {
            return match given.has('q') {
                true => Ok(Flow::GoOn),
                false => Err("no alternate screen".into()),
            };
        }
        let history = terminal.history();
        let last = terminal.rows as isize - 1;
        let place = |letter: char, start: isize, usual: isize| match given.get(letter) {
            None => Ok(usual),
            Some("-") => Ok(start),
            Some(text) => text
                .parse::<isize>()
                .map_err(|_| format!("invalid line: {text}")),
        };
        let first = -(history.len() as isize);
        let start = place('S', first, 0)?.clamp(first, last);
        let end = place('E', last, last)?.clamp(first, last);
        let (start, end) = (start.min(end), start.max(end));
        let line = |at: isize| match usize::try_from(at) {
            Ok(row) => terminal.cells()[row * terminal.columns..][..terminal.columns].to_vec(),
            Err(_) => history[(at - first) as usize].clone(),
        };
        let lines: Vec<_> = (start..=end).map(line).collect();
        let text = text_with_ends(
            &lines,
            given.has('e'),
            given.has('J'),
            given.has('N') || given.has('J'),
        );
        if given.has('p') {
            self.say(id, text.strip_suffix('\n').unwrap_or(&text));
        } else {
            self.add_buffer(given.get('b'), text.into_bytes());
        }
        Ok(Flow::GoOn)
    }

    pub fn clear_history(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        if let Some(pane) = self.panes.get_mut(&target.pane) {
            pane.terminal.forget_history();
            pane.scroll = pane.scroll.map(|_| 0);
        }
        Ok(Flow::GoOn)
    }

    pub fn copy_mode(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        if let Some(pane) = self.panes.get_mut(&target.pane) {
            let page = if given.has('u') {
                pane.terminal.rows.saturating_sub(1)
            } else {
                0
            };
            let up = pane.scroll.unwrap_or(0) + page;
            pane.scroll = (!given.has('q')).then(|| up.min(pane.terminal.history().len()));
        }
        Ok(Flow::GoOn)
    }

    pub fn pipe_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        if given.has('I') {
            return Err("-I is not supported".into());
        }
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let had_one = self.panes[&target.pane].pipe.is_some();
        let command = given.words.first().map_or("", String::as_str);
        let command = if given.has('o') && had_one {
            ""
        } else {
            command
        };
        let command = self.show(command, Some(target), None);
        self.pipe_to(target.pane, &command)?;
        Ok(Flow::GoOn)
    }

    // Where they are

    pub fn select_pane(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        if given.has('l') {
            return self.last_pane(context, id, given);
        }
        let target = self.target(context, given.get('t'), Level::Pane)?;
        if let Some(title) = given.get('T') {
            let title = format!("\x1b]2;{}\x07", title.replace(char::is_control, ""));
            if let Some(pane) = self.panes.get_mut(&target.pane) {
                draw::feed(
                    &mut pane.terminal,
                    &mut Default::default(),
                    title.as_bytes(),
                );
            }
            return Ok(Flow::GoOn);
        }
        let Some(window) = self.windows.get_mut(&target.window) else {
            return Ok(Flow::GoOn);
        };
        let mut pane = target.pane;
        if let Some((_, side)) = SIDES.iter().find(|(letter, _)| given.has(*letter)) {
            let mut places = Vec::new();
            window.layout.place(window.area(), &mut places);
            pane = layout::neighbor(&places, pane, *side).unwrap_or(pane);
        }
        self.focus(pane);
        Ok(Flow::GoOn)
    }

    fn focus(&mut self, pane: usize) {
        if let Some(id) = self.window_of(pane)
            && let Some(window) = self.windows.get_mut(&id)
        {
            window.select(pane);
            self.arrange(id);
        }
    }

    pub fn last_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        let last = self.windows[&target.window]
            .last_active
            .ok_or("no last pane")?;
        self.focus(last);
        Ok(Flow::GoOn)
    }

    pub fn swap_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let by = match (given.has('U'), given.has('D')) {
            (true, _) => Some("{previous}"),
            (_, true) => Some("{next}"),
            _ => None,
        };
        let source = match by {
            // Relative to the target, and not to the one in front
            Some(by) => {
                let panes = self.windows[&target.window].layout.panes();
                let by = if by == "{next}" { 1 } else { -1 };
                let other = super::targets::step(&panes, target.pane, by);
                other
                    .and_then(|pane| self.of_pane(pane))
                    .ok_or("can't find pane")?
            }
            None => self.target(context, given.get('s'), Level::Pane)?,
        };
        let (one, other) = (source.pane, target.pane);
        for id in [source.window, target.window] {
            let Some(window) = self.windows.get_mut(&id) else {
                continue;
            };
            window.layout.swap(one, other);
            window.is_zoomed = false;
            // The one in front is still in this window, or its replacement is.
            if source.window != target.window {
                let replaced = |pane| match pane {
                    pane if pane == one => other,
                    pane if pane == other => one,
                    pane => pane,
                };
                window.active = replaced(window.active);
                window.last_active = window.last_active.map(replaced);
            }
            self.arrange(id);
            if source.window == target.window {
                break;
            }
        }
        Ok(Flow::GoOn)
    }

    pub fn break_pane(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let source = self.target(context, given.get('s'), Level::Pane)?;
        if self.windows[&source.window].layout.panes().len() == 1 {
            return Err("can't break with only one pane".into());
        }
        let session = match given.get('t') {
            Some(wanted) => {
                self.target(context, Some(wanted.trim_end_matches(':')), Level::Session)?
                    .session
            }
            None => source.session,
        };
        if let Some(window) = self.windows.get_mut(&source.window) {
            window.layout.remove(source.pane);
            window.is_zoomed = false;
            let panes = window.layout.panes();
            window.last_active = window.last_active.filter(|last| panes.contains(last));
            if window.active == source.pane {
                window.active = window.last_active.take().unwrap_or(panes[0]);
            }
        }
        self.arrange(source.window);
        let index = self.free_index(session);
        let new = self.next_id(Kind::Window);
        let size = self.sessions[&session].size;
        let window = Window::new(
            session,
            given.get('n').map(str::to_owned),
            source.pane,
            size,
        );
        self.windows.insert(new, window);
        if let Some(session) = self.sessions.get_mut(&session) {
            session.windows.insert(index, new);
        }
        self.arrange(new);
        self.name_windows();
        if !given.has('d') {
            self.show_window(new);
        }
        self.tell_new(
            id,
            given,
            "#{session_name}:#{window_index}.#{pane_index}",
            self.in_window(new),
        );
        Ok(Flow::GoOn)
    }

    pub fn resize_pane(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Pane)?;
        let Some(window) = self.windows.get_mut(&target.window) else {
            return Ok(Flow::GoOn);
        };
        if given.has('Z') {
            let is_zoomed = window.is_zoomed && window.active == target.pane;
            window.select(target.pane);
            window.is_zoomed = !is_zoomed && window.layout.panes().len() > 1;
            self.arrange(target.window);
            return Ok(Flow::GoOn);
        }
        let by = given.words.first().map_or(Ok(1), |by| by.parse::<usize>());
        let by = by.map_err(|_| "adjustment invalid")?;
        window.is_zoomed = false;
        let area = window.area();
        window.layout.place(area, &mut Vec::new());
        for (letter, side) in SIDES {
            if given.has(letter) {
                window.layout.resize(target.pane, side, by);
            }
        }
        for (letter, whole, is_width) in [('x', area.columns, true), ('y', area.rows, false)] {
            if let Some(wanted) = given.get(letter) {
                let wanted = length(wanted, whole)?.max(1);
                make_size(&mut window.layout, target.pane, wanted, is_width, area);
            }
        }
        self.arrange(target.window);
        Ok(Flow::GoOn)
    }
}

/// Moves the line of a pane until it has a width or a height.
fn make_size(layout: &mut Node, pane: usize, wanted: usize, is_width: bool, area: layout::Area) {
    let size = |layout: &Node| {
        let mut places = Vec::new();
        layout.clone().place(area, &mut places);
        let own = places
            .into_iter()
            .find(|(other, _)| *other == pane)
            .map(|(_, area)| area);
        own.map_or(0, |own| if is_width { own.columns } else { own.rows })
    };
    let [back, forward] = if is_width {
        [Side::Left, Side::Right]
    } else {
        [Side::Up, Side::Down]
    };
    let now = size(layout);
    let by = wanted.abs_diff(now);
    // The line can be on either side, so one direction makes it larger and the other smaller.
    for side in [forward, back] {
        let mut tried = layout.clone();
        tried.resize(pane, side, by);
        if (size(&tried) > now) == (wanted > now) && size(&tried) != now {
            *layout = tried;
            return;
        }
    }
}
