//! What `-t` stands for: `session:window.pane`, or a number with `$`, `@`, or `%`.

use ristux_programs::glob;

use super::Context;
use crate::{
    layout::{self, Side},
    server::{ClientId, PaneId, Server, SessionId, WindowId},
};

/// A pane with its window and session.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub session: SessionId,
    pub window: WindowId,
    pub pane: PaneId,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Level {
    Session,
    Window,
    Pane,
}

/// Finds a name in a list: exactly, by its start, or as a pattern.
fn by_name<T: Copy>(wanted: &str, names: &[(&str, T)]) -> Option<T> {
    let exact = wanted.strip_prefix('=');
    let name = exact.unwrap_or(wanted);
    if let Some((_, found)) = names.iter().find(|(own, _)| *own == name) {
        return Some(*found);
    }
    if exact.is_some() || name.is_empty() {
        return None;
    }
    let only = |fits: &dyn Fn(&str) -> bool| {
        let mut found = names.iter().filter(|(own, _)| fits(own));
        found
            .next()
            .filter(|_| found.next().is_none())
            .map(|(_, found)| *found)
    };
    only(&|own| own.starts_with(name)).or_else(|| {
        only(&|own| glob::matches(name.as_bytes(), own.as_bytes(), glob::Options::default()))
    })
}

/// `+`, `-`, `+2`, and so on, as a distance.
fn offset(text: &str) -> Option<isize> {
    let number = |rest: &str| {
        if rest.is_empty() {
            Some(1)
        } else {
            rest.parse::<isize>().ok()
        }
    };
    match text.split_at_checked(1)? {
        ("+", rest) => number(rest),
        ("-", rest) => number(rest).map(|number| -number),
        _ => None,
    }
}

/// Goes from one to another one in a list, around its ends.
pub fn step<T: Copy + PartialEq>(list: &[T], from: T, by: isize) -> Option<T> {
    let at = list.iter().position(|item| *item == from)? as isize;
    list.get((at + by).rem_euclid(list.len() as isize) as usize)
        .copied()
}

impl Server {
    /// What a session shows.
    pub fn front(&self, session: SessionId) -> Option<Target> {
        let own = self.sessions.get(&session)?;
        let window = *own.windows.get(&own.current)?;
        self.in_window(window)
    }

    pub fn in_window(&self, window: WindowId) -> Option<Target> {
        let own = self.windows.get(&window)?;
        Some(Target {
            session: own.session,
            window,
            pane: own.active,
        })
    }

    pub fn of_pane(&self, pane: PaneId) -> Option<Target> {
        let target = self.in_window(self.window_of(pane)?)?;
        Some(Target { pane, ..target })
    }

    /// Where a command without a target belongs.
    pub fn current(&self, context: &Context) -> Option<Target> {
        let of_pane = || self.of_pane(context.pane?);
        let of_session = || self.front(context.session?);
        let latest = || {
            let latest = self
                .sessions
                .iter()
                .max_by_key(|(_, session)| session.activity)?;
            self.front(*latest.0)
        };
        of_pane().or_else(of_session).or_else(latest)
    }

    fn find_session(&self, wanted: &str) -> Option<SessionId> {
        if let Some(number) = wanted.strip_prefix('$') {
            let id = number.parse().ok()?;
            return self.sessions.contains_key(&id).then_some(id);
        }
        let names: Vec<_> = self
            .sessions
            .iter()
            .map(|(id, own)| (own.name.as_str(), *id))
            .collect();
        by_name(wanted, &names)
    }

    fn find_window(&self, session: SessionId, wanted: &str) -> Option<WindowId> {
        if let Some(number) = wanted.strip_prefix('@') {
            let id = number.parse().ok()?;
            return self.windows.contains_key(&id).then_some(id);
        }
        let session = self.sessions.get(&session)?;
        let windows = &session.windows;
        let indexes: Vec<_> = windows.keys().copied().collect();
        let special = match wanted {
            "!" | "{last}" => Some(session.last?),
            "^" | "{start}" => indexes.first().copied(),
            "$" | "{end}" => indexes.last().copied(),
            "{next}" => step(&indexes, session.current, 1),
            "{previous}" => step(&indexes, session.current, -1),
            _ => offset(wanted).and_then(|by| step(&indexes, session.current, by)),
        };
        if let Some(index) = special {
            return windows.get(&index).copied();
        }
        let number = wanted
            .strip_prefix('=')
            .unwrap_or(wanted)
            .parse::<usize>()
            .ok();
        if let Some(window) = number.and_then(|index| windows.get(&index)) {
            return Some(*window);
        }
        let name = |id: &WindowId| Some((self.windows.get(id)?.name.as_str(), *id));
        by_name(
            wanted,
            &windows.values().filter_map(name).collect::<Vec<_>>(),
        )
    }

    fn find_pane(&self, window: WindowId, wanted: &str) -> Option<PaneId> {
        if let Some(number) = wanted.strip_prefix('%') {
            let id = number.parse().ok()?;
            return self.panes.contains_key(&id).then_some(id);
        }
        let own = self.windows.get(&window)?;
        let panes = own.layout.panes();
        let to = |side: Side| {
            let mut layout = own.layout.clone();
            let mut places = Vec::new();
            layout.place(own.area(), &mut places);
            layout::neighbor(&places, own.active, side)
        };
        match wanted {
            "!" | "{last}" => return own.last_active,
            "{next}" => return step(&panes, own.active, 1),
            "{previous}" => return step(&panes, own.active, -1),
            "{top-left}" | "{top}" | "{left}" => return panes.first().copied(),
            "{bottom-right}" | "{bottom}" | "{right}" => return panes.last().copied(),
            "{up-of}" => return to(Side::Up),
            "{down-of}" => return to(Side::Down),
            "{left-of}" => return to(Side::Left),
            "{right-of}" => return to(Side::Right),
            _ => {}
        }
        if let Some(by) = offset(wanted) {
            return step(&panes, own.active, by);
        }
        let base = self
            .option("pane-base-index", Some(own.session), Some(window))
            .parse()
            .unwrap_or(0);
        panes
            .get(wanted.parse::<usize>().ok()?.checked_sub(base)?)
            .copied()
    }

    /// Finds what is meant, or says what cannot be found.
    pub fn target(
        &self,
        context: &Context,
        wanted: Option<&str>,
        level: Level,
    ) -> Result<Target, String> {
        let current = self.current(context);
        let none = || match self.sessions.is_empty() {
            true => "no sessions".to_owned(),
            false => "no current target".to_owned(),
        };
        let wanted = match wanted {
            None | Some("" | ".") => return current.ok_or_else(none),
            Some(wanted) => wanted,
        };
        let no_session = |name: &str| format!("can't find session: {name}");
        let no_window = |name: &str| format!("can't find window: {name}");
        let no_pane = |name: &str| format!("can't find pane: {name}");
        let front_of = |name: &str| self.find_session(name).and_then(|id| self.front(id));

        let (session, rest) = match wanted.split_once(':') {
            Some((session, rest)) => (Some(session), rest),
            None => (None, wanted),
        };
        let base = match session {
            Some("") => Some(current.ok_or_else(none)?),
            Some(name) => Some(front_of(name).ok_or_else(|| no_session(name))?),
            None => None,
        };
        if let Some(base) = base {
            let (window, pane) = match rest.rsplit_once('.') {
                Some((window, pane)) => (window, Some(pane)),
                None if rest.starts_with('%') => ("", Some(rest)),
                None => (rest, None),
            };
            let target = match window {
                "" => base,
                name => {
                    let found = self.find_window(base.session, name);
                    // A name can have a dot in it.
                    let (found, has_pane) =
                        match found.or_else(|| self.find_window(base.session, rest)) {
                            Some(window) => (window, found.is_some()),
                            None => return Err(no_window(name)),
                        };
                    let target = self.in_window(found).ok_or_else(|| no_window(name))?;
                    if !has_pane {
                        return Ok(target);
                    }
                    target
                }
            };
            return match pane.filter(|pane| !pane.is_empty() && level == Level::Pane) {
                Some(name) => {
                    let pane = self
                        .find_pane(target.window, name)
                        .ok_or_else(|| no_pane(name))?;
                    self.of_pane(pane).ok_or_else(|| no_pane(name))
                }
                None => Ok(target),
            };
        }

        // A number that says what it is
        let by_number = match wanted.as_bytes()[0] {
            b'$' if wanted.len() > 1 => return front_of(wanted).ok_or_else(|| no_session(wanted)),
            b'@' => Some(
                self.find_window(0, wanted)
                    .and_then(|id| self.in_window(id))
                    .ok_or_else(|| no_window(wanted)),
            ),
            b'%' => Some(
                self.find_pane(0, wanted)
                    .and_then(|id| self.of_pane(id))
                    .ok_or_else(|| no_pane(wanted)),
            ),
            _ => None,
        };
        if let Some(found) = by_number {
            return found;
        }
        let in_current = |name: &str| {
            let window = self.find_window(current?.session, name)?;
            self.in_window(window)
        };
        match level {
            Level::Session => front_of(wanted).ok_or_else(|| no_session(wanted)),
            Level::Window => in_current(wanted)
                .or_else(|| front_of(wanted))
                .ok_or_else(|| no_window(wanted)),
            Level::Pane => {
                if let Some((window, pane)) = wanted.rsplit_once('.') {
                    let base = match window {
                        "" => current,
                        name => in_current(name).or_else(|| front_of(name)),
                    };
                    if let Some(base) = base {
                        let pane = self
                            .find_pane(base.window, pane)
                            .ok_or_else(|| no_pane(pane))?;
                        return self.of_pane(pane).ok_or_else(|| no_pane(wanted));
                    }
                }
                let pane = current.and_then(|current| self.find_pane(current.window, wanted));
                pane.and_then(|pane| self.of_pane(pane))
                    .or_else(|| in_current(wanted))
                    .or_else(|| front_of(wanted))
                    .ok_or_else(|| no_pane(wanted))
            }
        }
    }

    /// The client that a command is about: the one with this terminal, the one that gave it, or
    /// one that looks at the same session.
    pub fn target_client(
        &self,
        context: &Context,
        id: ClientId,
        wanted: Option<&str>,
    ) -> Result<ClientId, String> {
        let attached = || {
            self.clients
                .iter()
                .filter(|(_, client)| client.session.is_some())
        };
        if let Some(wanted) = wanted {
            let fits = |context: &Context| {
                context.terminal.as_deref().is_some_and(|name| {
                    name == wanted || name.strip_prefix("/dev/") == Some(wanted)
                })
            };
            let mut found = attached().filter(|(_, client)| fits(&client.context));
            return found
                .next()
                .map(|(id, _)| *id)
                .ok_or_else(|| format!("can't find client: {wanted}"));
        }
        if self
            .clients
            .get(&id)
            .is_some_and(|client| client.session.is_some())
        {
            return Ok(id);
        }
        let session = self.current(context).map(|target| target.session);
        let same = attached().find(|(_, client)| client.session == session);
        same.or_else(|| attached().next())
            .map(|(id, _)| *id)
            .ok_or_else(|| "no current client".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_found() {
        let names = [("work", 1), ("worker", 2), ("other", 3)];
        assert_eq!(by_name("work", &names), Some(1));
        assert_eq!(by_name("wor", &names), None);
        assert_eq!(by_name("oth", &names), Some(3));
        assert_eq!(by_name("=oth", &names), None);
        assert_eq!(by_name("*r", &names), None);
        assert_eq!(by_name("*ker", &names), Some(2));
        assert_eq!(
            (offset("+"), offset("-2"), offset("2")),
            (Some(1), Some(-2), None)
        );
        assert_eq!(
            (step(&[1, 5, 7], 7, 1), step(&[1, 5, 7], 1, -1)),
            (Some(1), Some(7))
        );
    }
}
