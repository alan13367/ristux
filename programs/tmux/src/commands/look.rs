//! What the names in a format stand for.

use super::{Context, Done, Flow, Given, targets::Target};
use crate::{
    formats,
    server::{ClientId, PaneId, Server, SessionId, WindowId},
};

/// The name of the computer.
fn host() -> String {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    name.trim().to_owned()
}

impl Server {
    /// The value of a name for these, or of the option that is called so.
    pub fn look(
        &self,
        name: &str,
        session: Option<SessionId>,
        pane: Option<PaneId>,
        client: Option<ClientId>,
    ) -> Option<String> {
        let window = pane.and_then(|pane| self.window_of(pane));
        let flag = |is_so: bool| Some(if is_so { "1" } else { "0" }.to_owned());
        let of_session = session.and_then(|id| self.sessions.get(&id));
        let of_client = client.and_then(|id| self.clients.get(&id));
        match name {
            "session_name" => of_session.map(|own| own.name.clone()),
            "session_id" => session.map(|id| format!("${id}")),
            "session_windows" => of_session.map(|own| own.windows.len().to_string()),
            "session_created" => of_session.map(|own| own.created.to_string()),
            "session_activity" => of_session.map(|own| own.used_at.to_string()),
            "session_path" => of_session.map(|own| own.directory.clone()),
            "session_attached" => session.map(|id| self.clients_of(id).len().to_string()),
            "host" => Some(host()),
            "host_short" => Some(host().split('.').next().unwrap_or_default().to_owned()),
            "pid" => Some(std::process::id().to_string()),
            "version" => Some(crate::VERSION.to_owned()),
            "socket_path" => Some(self.path.clone()),
            "client_name" | "client_tty" => of_client.and_then(|own| own.context.terminal.clone()),
            "client_height" => of_client.map(|own| own.size.0.to_string()),
            "client_width" => of_client.map(|own| own.size.1.to_string()),
            "client_session" => {
                let session = self.sessions.get(&of_client?.session?)?;
                Some(session.name.clone())
            }
            "client_readonly" => flag(of_client?.is_read_only),
            _ if name.starts_with("window_") => self
                .look_at_window(name, window?)
                .or_else(|| self.any_option(name, session, window)),
            _ => {
                let found = pane
                    .zip(window)
                    .and_then(|(pane, window)| self.look_at_pane(name, pane, window));
                found.or_else(|| self.any_option(name, session, window))
            }
        }
    }

    fn any_option(
        &self,
        name: &str,
        session: Option<SessionId>,
        window: Option<WindowId>,
    ) -> Option<String> {
        Some(self.option(name, session, window)).filter(|value| !value.is_empty())
    }

    fn look_at_window(&self, name: &str, id: WindowId) -> Option<String> {
        let window = self.windows.get(&id)?;
        let session = self.sessions.get(&window.session);
        let index = self.index_of(id);
        let is_active = index.is_some() && session.map(|session| session.current) == index;
        let is_last = index.is_some() && session.and_then(|session| session.last) == index;
        Some(match name {
            "window_name" => window.name.clone(),
            "window_index" => index?.to_string(),
            "window_id" => format!("@{id}"),
            "window_active" => usize::from(is_active).to_string(),
            "window_last_flag" => usize::from(is_last).to_string(),
            "window_zoomed_flag" => usize::from(window.is_zoomed).to_string(),
            "window_panes" => window.layout.panes().len().to_string(),
            "window_height" => window.size.0.to_string(),
            "window_width" => window.size.1.to_string(),
            "window_flags" | "window_raw_flags" => {
                let flag = |is_so: bool, text: &'static str| if is_so { text } else { "" };
                [
                    flag(is_active, "*"),
                    flag(is_last, "-"),
                    flag(window.is_zoomed, "Z"),
                ]
                .concat()
            }
            "window_layout" | "window_visible_layout" => {
                let mut layout = window.layout.clone();
                layout.place(window.area(), &mut Vec::new());
                layout.describe(window.area())
            }
            _ => return None,
        })
    }

    fn look_at_pane(&self, name: &str, id: PaneId, window: WindowId) -> Option<String> {
        let pane = self.panes.get(&id)?;
        let window_id = window;
        let window = self.windows.get(&window)?;
        let terminal = &pane.terminal;
        let place = || {
            let mut places = Vec::new();
            window.layout.clone().place(window.area(), &mut places);
            places
                .into_iter()
                .find(|(pane, _)| *pane == id)
                .map(|(_, area)| area)
        };
        let number = |is_so: bool| usize::from(is_so).to_string();
        Some(match name {
            "pane_id" => format!("%{id}"),
            "pane_index" => {
                let base = self.option("pane-base-index", Some(window.session), Some(window_id));
                let at = window.layout.panes().iter().position(|pane| *pane == id)?;
                (at + base.parse().unwrap_or(0)).to_string()
            }
            "pane_title" if terminal.title().is_empty() => host(),
            "pane_title" => terminal.title().to_owned(),
            "pane_height" => terminal.rows.to_string(),
            "pane_width" => terminal.columns.to_string(),
            "pane_top" => place()?.row.to_string(),
            "pane_left" => place()?.column.to_string(),
            "pane_bottom" => (place()?.row + place()?.rows - 1).to_string(),
            "pane_right" => (place()?.column + place()?.columns - 1).to_string(),
            "pane_active" => number(window.active == id),
            "pane_dead" => number(pane.dead.is_some()),
            "pane_dead_status" => pane.dead?.to_string(),
            "pane_in_mode" => number(pane.scroll.is_some()),
            "pane_mode" => pane.scroll.map(|_| "copy-mode".to_owned())?,
            "scroll_position" => pane.scroll?.to_string(),
            "pane_pipe" => number(pane.pipe.is_some()),
            "pane_pid" => pane.shell.process().to_string(),
            "pane_tty" => pane.shell.path().to_owned(),
            "pane_start_command" => pane.start_command.clone(),
            "pane_current_command" => self.front_of(id)?.0,
            "pane_current_path" => self.directory_of(id)?,
            "alternate_on" => number(terminal.is_alternate()),
            "cursor_x" => terminal.position().1.to_string(),
            "cursor_y" => terminal.position().0.to_string(),
            "cursor_flag" => number(terminal.cursor().is_some()),
            "history_size" => terminal.history().len().to_string(),
            "history_limit" => terminal.most_history.to_string(),
            "history_bytes" => {
                let cells: usize = terminal.history().iter().map(Vec::len).sum();
                (cells * size_of::<ristux_terminal::Cell>()).to_string()
            }
            _ => return None,
        })
    }

    /// Fills in a format for a target.
    pub fn show(&self, format: &str, target: Option<Target>, client: Option<ClientId>) -> String {
        let session = target.map(|target| target.session);
        let pane = target.map(|target| target.pane);
        formats::expand(format, &|name| self.look(name, session, pane, client))
    }

    /// Shows a line for each target, or only for those that fit a filter.
    pub fn list(&mut self, id: ClientId, given: &Given, usual: &str, targets: Vec<Target>) -> Done {
        let format = given.get('F').unwrap_or(usual);
        let fits = |target: &Target| {
            given
                .get('f')
                .is_none_or(|filter| !matches!(&*self.show(filter, Some(*target), None), "" | "0"))
        };
        let lines: Vec<_> = targets
            .into_iter()
            .filter(fits)
            .map(|target| self.show(format, Some(target), None))
            .collect();
        if !lines.is_empty() {
            self.say(id, &lines.join("\n"));
        }
        Ok(Flow::GoOn)
    }

    pub fn display_message(&mut self, context: &Context, id: ClientId, given: &Given) -> Done {
        const USUAL: &str = "[#{session_name}] #{window_index}:#{window_name}, current pane \
            #{pane_index} - (%H:%M %d-%b-%y)";
        let target = match given.get('t') {
            Some(wanted) => {
                Some(self.target(context, Some(wanted), super::targets::Level::Pane)?)
            }
            None => self.current(context),
        };
        let format = given
            .words
            .first()
            .map(String::as_str)
            .or(given.get('F'))
            .unwrap_or(USUAL);
        let viewer = self.target_client(context, id, given.get('c')).ok();
        if given.has('a') {
            const NAMES: &str = "alternate_on client_height client_name client_session client_width \
                cursor_flag cursor_x cursor_y history_bytes history_limit history_size host host_short \
                pane_active pane_bottom pane_current_command pane_current_path pane_dead pane_height \
                pane_id pane_in_mode pane_index pane_left pane_pid pane_pipe pane_right \
                pane_start_command pane_title pane_top pane_tty pane_width pid session_activity \
                session_attached session_created session_id session_name session_path session_windows \
                socket_path version window_active window_flags window_height window_id window_index \
                window_last_flag window_layout window_name window_panes window_width window_zoomed_flag";
            let line = |name: &str| {
                format!(
                    "{name}={}",
                    self.show(&format!("#{{{name}}}"), target, viewer)
                )
            };
            let lines: Vec<_> = NAMES.split_whitespace().map(line).collect();
            self.say(id, &lines.join("\n"));
            return Ok(Flow::GoOn);
        }
        let text = match given.has('l') {
            true => format.to_owned(),
            false => {
                // Only the format can have times, and not what comes in place of the names.
                let time = ristux_programs::dates::now();
                let parts = ristux_programs::dates::parts(time, false);
                let format = ristux_programs::dates::format(format.as_bytes(), time, &parts);
                self.show(&String::from_utf8_lossy(&format), target, viewer)
            }
        };
        if given.has('p') {
            self.say(id, &text);
        } else if let Some(viewer) = viewer {
            self.say(viewer, &text);
        }
        Ok(Flow::GoOn)
    }
}
