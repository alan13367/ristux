//! Commands for windows.

use super::{
    Context, Done, Flow, Given,
    sessions::path_from,
    targets::{Level, Target},
};
use crate::{
    layout::Node,
    server::{ClientId, Server, SessionId, WindowId},
};

const ARRANGEMENTS: [&str; 5] = [
    "even-horizontal",
    "even-vertical",
    "main-horizontal",
    "main-vertical",
    "tiled",
];

impl Server {
    /// Puts a window in front of its session.
    pub fn show_window(&mut self, window: WindowId) {
        let index = self.index_of(window);
        let session = self.windows.get(&window).map(|window| window.session);
        let session = session.and_then(|id| self.sessions.get_mut(&id));
        if let Some((session, index)) = session.zip(index)
            && session.current != index
        {
            session.last = Some(session.current);
            session.current = index;
        }
        self.changed();
    }

    /// Where a new window goes: a session, and maybe a number.
    fn place_for(
        &self,
        context: &Context,
        wanted: Option<&str>,
    ) -> Result<(SessionId, Option<usize>), String> {
        let Some(wanted) = wanted else {
            return Ok((self.target(context, None, Level::Session)?.session, None));
        };
        if let Some((session, index)) = wanted.split_once(':') {
            let session = Some(session).filter(|name| !name.is_empty());
            let session = self.target(context, session, Level::Session)?.session;
            if index.is_empty() {
                return Ok((session, None));
            }
            let index = index
                .parse()
                .map_err(|_| format!("can't find window: {index}"))?;
            return Ok((session, Some(index)));
        }
        match wanted.parse() {
            Ok(index) if self.target(context, None, Level::Session).is_ok() => Ok((
                self.target(context, None, Level::Session)?.session,
                Some(index),
            )),
            _ => Ok((
                self.target(context, Some(wanted), Level::Window)?.session,
                None,
            )),
        }
    }

    pub fn free_index(&self, session: SessionId) -> usize {
        let base = self.number("base-index", Some(session));
        let windows = self.sessions.get(&session).map(|session| &session.windows);
        let mut all = base..;
        let is_free = |index: &usize| windows.is_none_or(|windows| !windows.contains_key(index));
        all.find(is_free).unwrap_or(base)
    }

    /// Moves windows up until a number is free.
    fn make_room(&mut self, session: SessionId, index: usize) {
        let Some(session) = self.sessions.get_mut(&session) else {
            return;
        };
        let mut free = index;
        while session.windows.contains_key(&free) {
            free += 1;
        }
        while free > index {
            if let Some(window) = session.windows.remove(&(free - 1)) {
                session.windows.insert(free, window);
            }
            let moved = |at: usize| if at == free - 1 { free } else { at };
            session.current = moved(session.current);
            session.last = session.last.map(moved);
            free -= 1;
        }
    }

    pub fn new_window(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        let (session, mut index) = if given.has('a') || given.has('b') {
            let target = self.target(context, given.get('t'), Level::Window)?;
            let index = self.index_of(target.window).unwrap_or(0) + usize::from(!given.has('b'));
            self.make_room(target.session, index);
            (target.session, Some(index))
        } else {
            self.place_for(context, given.get('t'))?
        };
        if given.has('S')
            && let Some(name) = given.get('n')
        {
            let windows = self.sessions[&session].windows.values();
            let known = windows.copied().find(|id| self.windows[id].name == name);
            if let Some(known) = known {
                self.show_window(known);
                return Ok(Flow::GoOn);
            }
        }
        let old = index.and_then(|index| self.sessions[&session].windows.get(&index).copied());
        if old.is_some() && !given.has('k') {
            return Err(format!(
                "create window failed: index {} in use",
                index.unwrap_or(0)
            ));
        }
        let own = self
            .current(context)
            .filter(|target| target.session == session);
        let directory = match given.get('c') {
            Some(path) => path_from(
                context,
                &self.show(path, own.or_else(|| self.front(session)), None),
            ),
            None if context.pane.is_some()
                || self
                    .clients
                    .get(&id)
                    .is_some_and(|client| client.session.is_none()) =>
            {
                context.directory.clone()
            }
            None => self.sessions[&session].directory.clone(),
        };
        let name = given.get('n').map(str::to_owned);
        let index = *index.get_or_insert_with(|| self.free_index(session));
        let window = self.open_window(
            session,
            index,
            name,
            &given.words,
            &directory,
            &given.all('e'),
        )?;
        if let Some(old) = old {
            self.forget_window(old);
        }
        if !given.has('d') {
            self.show_window(window);
        }
        self.tell_new(
            id,
            given,
            "#{session_name}:#{window_index}.#{pane_index}",
            self.in_window(window),
        );
        Ok(Flow::GoOn)
    }

    /// Ends a window whose number another one already has.
    fn forget_window(&mut self, id: WindowId) {
        if let Some(window) = self.windows.remove(&id) {
            window
                .layout
                .panes()
                .iter()
                .for_each(|pane| drop(self.panes.remove(pane)));
        }
    }

    /// With `-P`, says what was made.
    pub fn tell_new(&mut self, id: ClientId, given: &Given, usual: &str, target: Option<Target>) {
        if given.has('P') {
            let text = self.show(given.get('F').unwrap_or(usual), target, None);
            self.say(id, &text);
        }
    }

    pub fn list_windows(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "#{window_index}: #{window_name}#{window_raw_flags} (#{window_panes} panes) \
            [#{window_width}x#{window_height}] [layout #{window_layout}] #{window_id}#{?window_active, (active),}";
        let sessions = match given.has('a') {
            true => self.sessions.keys().copied().collect(),
            false => vec![
                self.target(context, given.get('t'), Level::Session)?
                    .session,
            ],
        };
        let windows = sessions
            .iter()
            .flat_map(|id| self.sessions[id].windows.values());
        let targets = windows.filter_map(|id| self.in_window(*id)).collect();
        let usual = match given.has('a') {
            true => format!("#{{session_name}}:{USUAL}"),
            false => USUAL.to_owned(),
        };
        self.list(id, given, &usual, targets)
    }

    pub fn kill_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        if given.has('a') {
            let windows: Vec<_> = self.sessions[&target.session]
                .windows
                .values()
                .copied()
                .collect();
            windows
                .into_iter()
                .filter(|id| *id != target.window)
                .for_each(|id| self.close_window(id));
        } else {
            self.close_window(target.window);
        }
        Ok(Flow::GoOn)
    }

    pub fn rename_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        let name = given
            .words
            .first()
            .ok_or("command rename-window: too few arguments (need at least 1)")?;
        if let Some(window) = self.windows.get_mut(&target.window) {
            window.name = name.replace(char::is_control, "");
            window.has_own_name = true;
        }
        Ok(Flow::GoOn)
    }

    pub fn select_window(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        for (letter, action) in [
            ('l', Self::last_window as super::Action),
            ('n', Self::next_window),
            ('p', Self::previous_window),
        ] {
            if given.has(letter) {
                return action(self, context, id, given);
            }
        }
        let target = self.target(context, given.get('t'), Level::Window)?;
        self.show_window(target.window);
        Ok(Flow::GoOn)
    }

    fn go_to(&mut self, context: &Context, given: &Given, wanted: &str, what: &str) -> Done {
        let session = given.get('t').map(|name| name.trim_end_matches(':'));
        let target = self.target(context, session, Level::Session)?;
        let found = self.target(
            context,
            Some(&format!("${}:{wanted}", target.session)),
            Level::Window,
        );
        let found = found.map_err(|_| format!("no {what} window"))?;
        self.show_window(found.window);
        Ok(Flow::GoOn)
    }

    pub fn last_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        self.go_to(context, given, "{last}", "last")
    }

    pub fn next_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        self.go_to(context, given, "{next}", "next")
    }

    pub fn previous_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        self.go_to(context, given, "{previous}", "previous")
    }

    pub fn move_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        if given.has('r') {
            let session = self
                .target(context, given.get('t'), Level::Session)?
                .session;
            let base = self.number("base-index", Some(session));
            if let Some(session) = self.sessions.get_mut(&session) {
                let new = |old: usize| base + session.windows.range(..old).count();
                (session.current, session.last) = (new(session.current), session.last.map(new));
                session.windows = (base..).zip(session.windows.values().copied()).collect();
            }
            return Ok(Flow::GoOn);
        }
        let source = self.target(context, given.get('s'), Level::Window)?;
        let (session, index) = self.place_for(context, given.get('t'))?;
        let index = index.unwrap_or_else(|| self.free_index(session));
        let old = self.sessions[&session].windows.get(&index).copied();
        if old == Some(source.window) {
            return Ok(Flow::GoOn);
        }
        if old.is_some() && !given.has('k') {
            return Err(format!("index in use: {index}"));
        }
        if let Some(old) = old {
            self.close_window(old);
        }
        let was_shown = self
            .sessions
            .get(&source.session)
            .is_some_and(|own| self.index_of(source.window) == Some(own.current));
        self.take_window(source.window, session, index);
        if !given.has('d') && was_shown || session != source.session && !given.has('d') {
            self.show_window(source.window);
        }
        Ok(Flow::GoOn)
    }

    /// Gives a window to a session. The one that it was in ends when it was the last one there.
    fn take_window(&mut self, id: WindowId, session: SessionId, index: usize) {
        let before = self.windows.get(&id).map(|window| window.session);
        let Some((old, old_index)) = before.zip(self.index_of(id)) else {
            return;
        };
        let Some(size) = self.sessions.get(&session).map(|session| session.size) else {
            return;
        };
        let mut is_empty = false;
        if let Some(own) = self.sessions.get_mut(&old) {
            own.windows.remove(&old_index);
            is_empty = own.windows.is_empty();
            own.last = own.last.filter(|last| *last != old_index);
            if own.current == old_index {
                let next = own
                    .last
                    .take()
                    .or_else(|| own.windows.keys().next().copied());
                own.current = next.unwrap_or(index);
            }
        }
        if let Some(own) = self.sessions.get_mut(&session) {
            own.windows.insert(index, id);
        }
        if let Some(window) = self.windows.get_mut(&id) {
            window.session = session;
            window.size = size;
        }
        if is_empty && old != session {
            self.close_session(old);
        }
        self.arrange(id);
    }

    pub fn swap_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let source = self.target(context, given.get('s'), Level::Window)?;
        let target = self.target(context, given.get('t'), Level::Window)?;
        let indexes = self
            .index_of(source.window)
            .zip(self.index_of(target.window));
        let Some((one, other)) = indexes else {
            return Ok(Flow::GoOn);
        };
        for (window, session, index) in [
            (source.window, target.session, other),
            (target.window, source.session, one),
        ] {
            let Some(own) = self.sessions.get_mut(&session) else {
                continue;
            };
            own.windows.insert(index, window);
            let size = own.size;
            if let Some(window) = self.windows.get_mut(&window) {
                (window.session, window.size) = (session, size);
            }
            self.arrange(window);
        }
        if !given.has('d') {
            self.show_window(source.window);
        }
        Ok(Flow::GoOn)
    }

    pub fn resize_window(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        let by = given.words.first().map_or(Ok(1), |by| by.parse::<usize>());
        let by = by.map_err(|_| "adjustment invalid")?;
        let Some(window) = self.windows.get_mut(&target.window) else {
            return Ok(Flow::GoOn);
        };
        let (mut rows, mut columns) = window.size;
        rows = given.number('y')?.unwrap_or(rows);
        columns = given.number('x')?.unwrap_or(columns);
        for (letter, value) in [('U', &mut rows), ('L', &mut columns)] {
            if given.has(letter) {
                *value = value.saturating_sub(by);
            }
        }
        for (letter, value) in [('D', &mut rows), ('R', &mut columns)] {
            if given.has(letter) {
                *value = value.saturating_add(by);
            }
        }
        window.size = (rows.clamp(1, 1000), columns.clamp(2, 1000));
        self.arrange(target.window);
        Ok(Flow::GoOn)
    }

    // How panes are arranged

    pub fn select_layout(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        let name = given.words.first().map_or("tiled", String::as_str);
        let name = if given.has('E') {
            "even-vertical"
        } else {
            name
        };
        let known: Vec<_> = ARRANGEMENTS
            .into_iter()
            .filter(|known| known.starts_with(name))
            .collect();
        let Some(window) = self.windows.get_mut(&target.window) else {
            return Ok(Flow::GoOn);
        };
        let layout = match known[..] {
            [known] => Node::arranged(known, &window.layout.panes()),
            _ => None,
        };
        window.layout = layout.ok_or_else(|| format!("invalid layout: {name}"))?;
        window.is_zoomed = false;
        self.arrange(target.window);
        Ok(Flow::GoOn)
    }

    pub fn next_layout(&mut self, context: &Context, _: ClientId, given: &Given) -> Done {
        let target = self.target(context, given.get('t'), Level::Window)?;
        let Some(window) = self.windows.get_mut(&target.window) else {
            return Ok(Flow::GoOn);
        };
        let panes = window.layout.panes();
        let known = |name: &&str| Node::arranged(name, &panes).map(|layout| shape(&layout));
        let now = ARRANGEMENTS
            .iter()
            .position(|name| known(name) == Some(shape(&window.layout)));
        let next = ARRANGEMENTS[now.map_or(0, |at| (at + 1) % ARRANGEMENTS.len())];
        if let Some(layout) = Node::arranged(next, &panes) {
            window.layout = layout;
        }
        window.is_zoomed = false;
        self.arrange(target.window);
        Ok(Flow::GoOn)
    }
}

/// An arrangement without its sizes.
fn shape(node: &Node) -> String {
    match node {
        Node::Pane(pane) => format!("{pane} "),
        Node::Split {
            is_side_by_side,
            parts,
        } => {
            let inner: String = parts.iter().map(|(node, _)| shape(node)).collect();
            format!("{is_side_by_side}({inner})")
        }
    }
}
