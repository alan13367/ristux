//! The commands of tmux, and what they have in common.

mod buffers;
mod look;
mod panes;
mod sessions;
mod settings;
mod targets;
mod windows;

use serde_json::Value;

use crate::server::{ClientId, PaneId, Server, SessionId};

/// Where a command comes from.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub session: Option<SessionId>,
    pub pane: Option<PaneId>,
    pub directory: String,
    /// The path of the terminal, if there is one.
    pub terminal: Option<String>,
    /// What came through standard input.
    pub input: String,
    pub is_inside: bool,
}

impl Context {
    pub fn new(head: &Value) -> Self {
        let text = |name: &str| head[name].as_str().map(str::to_owned);
        Self {
            session: None,
            pane: head["pane"].as_u64().map(|pane| pane as PaneId),
            directory: text("directory").unwrap_or_else(|| "/".into()),
            terminal: text("terminal"),
            input: text("input").unwrap_or_default(),
            is_inside: head["is_inside"] == true,
        }
    }
}

/// What a client does after a command.
pub enum Flow {
    GoOn,
    /// Something else goes on with the rest later.
    Wait,
}

pub type Done = Result<Flow, String>;

/// The options and the other words of a command.
pub struct Given {
    options: Vec<(char, String)>,
    pub words: Vec<String>,
}

impl Given {
    pub fn has(&self, letter: char) -> bool {
        self.options.iter().any(|(option, _)| *option == letter)
    }

    pub fn get(&self, letter: char) -> Option<&str> {
        let mut options = self.options.iter().rev();
        options
            .find(|(option, _)| *option == letter)
            .map(|(_, value)| value.as_str())
    }

    pub fn all(&self, letter: char) -> Vec<String> {
        let options = self.options.iter().filter(|(option, _)| *option == letter);
        options.map(|(_, value)| value.clone()).collect()
    }

    pub fn number(&self, letter: char) -> Result<Option<usize>, String> {
        let number = |text: &str| {
            text.parse()
                .map_err(|_| format!("-{letter} {text}: not a number"))
        };
        self.get(letter).map(number).transpose()
    }

    /// Options have a `:` after them in the list if a value follows.
    fn parse(name: &str, known: &str, most: usize, words: &[String]) -> Result<Self, String> {
        let mut options = Vec::new();
        let mut rest = words.iter();
        let mut others = Vec::new();
        while let Some(word) = rest.next() {
            let letters = match word.strip_prefix('-') {
                Some("-") => break,
                Some(letters) if !letters.is_empty() => letters,
                _ => {
                    others.push(word.clone());
                    break;
                }
            };
            for (at, letter) in letters.char_indices() {
                let found = known.find(letter).filter(|_| letter != ':');
                let found =
                    found.ok_or_else(|| format!("command {name}: unknown flag -{letter}"))?;
                if known[found + letter.len_utf8()..].starts_with(':') {
                    let value = match &letters[at + letter.len_utf8()..] {
                        "" => rest.next().cloned(),
                        value => Some(value.to_owned()),
                    };
                    let value = value
                        .ok_or_else(|| format!("command {name}: -{letter} expects an argument"))?;
                    options.push((letter, value));
                    break;
                }
                options.push((letter, String::new()));
            }
        }
        others.extend(rest.cloned());
        if others.len() > most {
            return Err(format!(
                "command {name}: too many arguments (need at most {most})"
            ));
        }
        Ok(Self {
            options,
            words: others,
        })
    }
}

type Action = fn(&mut Server, &Context, ClientId, &Given) -> Done;

/// The name, the short name, the options, and how many words can follow.
type Known = (&'static str, &'static str, &'static str, usize, Action);

const ANY: usize = usize::MAX;

const COMMANDS: &[Known] = &[
    (
        "attach-session",
        "attach",
        "c:dErt:x",
        0,
        Server::attach_session,
    ),
    ("bind-key", "bind", "nrN:T:", ANY, Server::bind_key),
    (
        "break-pane",
        "breakp",
        "abdPF:n:s:t:",
        0,
        Server::break_pane,
    ),
    (
        "capture-pane",
        "capturep",
        "aCeJNpPqTb:E:S:t:",
        0,
        Server::capture_pane,
    ),
    (
        "clear-history",
        "clearhist",
        "Ht:",
        0,
        Server::clear_history,
    ),
    (
        "command-prompt",
        "",
        "1beFiklNI:p:t:T:",
        1,
        Server::command_prompt,
    ),
    (
        "confirm-before",
        "confirm",
        "byc:p:t:",
        ANY,
        Server::confirm_before,
    ),
    ("copy-mode", "", "deHMqs:t:u", 0, Server::copy_mode),
    ("delete-buffer", "deleteb", "b:", 0, Server::delete_buffer),
    (
        "detach-client",
        "detach",
        "aE:s:t:P",
        0,
        Server::detach_client,
    ),
    (
        "display-message",
        "display",
        "aIlNpvc:d:F:t:",
        1,
        Server::display_message,
    ),
    ("has-session", "has", "t:", 0, Server::has_session),
    ("if-shell", "if", "bFt:", 3, Server::if_shell),
    ("kill-pane", "killp", "at:", 0, Server::kill_pane),
    ("kill-server", "", "", 0, Server::kill_server),
    ("kill-session", "", "aCt:", 0, Server::kill_session),
    ("kill-window", "killw", "at:", 0, Server::kill_window),
    ("last-pane", "lastp", "deZt:", 0, Server::last_pane),
    ("last-window", "last", "t:", 0, Server::last_window),
    ("list-buffers", "lsb", "F:f:", 0, Server::list_buffers),
    ("list-clients", "lsc", "F:f:t:", 0, Server::list_clients),
    ("list-commands", "lscm", "F:", 1, Server::list_commands),
    ("list-keys", "lsk", "1aNP:T:", 1, Server::list_keys),
    ("list-panes", "lsp", "asF:f:t:", 0, Server::list_panes),
    ("list-sessions", "ls", "F:f:", 0, Server::list_sessions),
    ("list-windows", "lsw", "aF:f:t:", 0, Server::list_windows),
    ("load-buffer", "loadb", "b:t:w", 1, Server::load_buffer),
    ("move-window", "movew", "abdkrs:t:", 0, Server::move_window),
    (
        "new-session",
        "new",
        "AdDEPXc:e:F:f:n:s:t:x:y:",
        ANY,
        Server::new_session,
    ),
    (
        "new-window",
        "neww",
        "abdkPSc:e:F:n:t:",
        ANY,
        Server::new_window,
    ),
    ("next-layout", "nextl", "t:", 0, Server::next_layout),
    ("next-window", "next", "at:", 0, Server::next_window),
    (
        "paste-buffer",
        "pasteb",
        "dprb:s:t:",
        0,
        Server::paste_buffer,
    ),
    ("pipe-pane", "pipep", "IOot:", 1, Server::pipe_pane),
    ("previous-window", "prev", "at:", 0, Server::previous_window),
    (
        "refresh-client",
        "refresh",
        "cDLRSUA:B:C:f:l:t:",
        1,
        Server::refresh_client,
    ),
    ("rename-session", "rename", "t:", 1, Server::rename_session),
    ("rename-window", "renamew", "t:", 1, Server::rename_window),
    (
        "resize-pane",
        "resizep",
        "DLMRTUZt:x:y:",
        1,
        Server::resize_pane,
    ),
    (
        "resize-window",
        "resizew",
        "aADLRUt:x:y:",
        1,
        Server::resize_window,
    ),
    (
        "respawn-pane",
        "respawnp",
        "kc:e:t:",
        ANY,
        Server::respawn_pane,
    ),
    ("run-shell", "run", "bCEc:d:t:", 1, Server::run_shell),
    ("save-buffer", "saveb", "ab:", 1, Server::save_buffer),
    (
        "select-layout",
        "selectl",
        "Enopt:",
        1,
        Server::select_layout,
    ),
    (
        "select-pane",
        "selectp",
        "DdegLlMmRt:T:UZP:",
        0,
        Server::select_pane,
    ),
    (
        "select-window",
        "selectw",
        "lnpTt:",
        0,
        Server::select_window,
    ),
    ("send-keys", "send", "FHKlMRXN:c:t:", ANY, Server::send_keys),
    ("send-prefix", "", "2t:", 0, Server::send_prefix),
    ("set-buffer", "setb", "ab:n:t:w", 1, Server::set_buffer),
    (
        "set-environment",
        "setenv",
        "Fhgrut:",
        2,
        Server::set_environment,
    ),
    ("set-option", "set", "aFgopqst:uUw", 2, Server::set_option),
    (
        "set-window-option",
        "setw",
        "aFgoqt:u",
        2,
        Server::set_option,
    ),
    ("show-buffer", "showb", "b:", 0, Server::show_buffer),
    (
        "show-environment",
        "showenv",
        "hgst:",
        1,
        Server::show_environment,
    ),
    (
        "show-options",
        "show",
        "AgHpqst:vw",
        1,
        Server::show_options,
    ),
    (
        "show-window-options",
        "showw",
        "gvt:",
        1,
        Server::show_options,
    ),
    ("source-file", "source", "Fnqvt:", ANY, Server::source_file),
    (
        "split-window",
        "splitw",
        "bdefhIPvZc:e:F:l:p:t:",
        ANY,
        Server::split_window,
    ),
    ("start-server", "start", "", 0, |_, _, _, _| Ok(Flow::GoOn)),
    ("swap-pane", "swapp", "dDUZs:t:", 0, Server::swap_pane),
    ("swap-window", "swapw", "ds:t:", 0, Server::swap_window),
    (
        "switch-client",
        "switchc",
        "ElnprZc:t:T:",
        0,
        Server::switch_client,
    ),
    ("unbind-key", "unbind", "anqT:", 1, Server::unbind_key),
    ("wait-for", "wait", "LSU", 1, Server::wait_for),
];

/// A command by its name, its short name, or the start of the name.
fn find(name: &str) -> Result<&'static Known, String> {
    if let Some(known) = COMMANDS
        .iter()
        .find(|known| known.0 == name || known.1 == name && !name.is_empty())
    {
        return Ok(known);
    }
    let like: Vec<_> = COMMANDS
        .iter()
        .filter(|known| known.0.starts_with(name))
        .collect();
    match like[..] {
        [known] => Ok(known),
        [] => Err(format!("unknown command: {name}")),
        _ => {
            let names: Vec<_> = like.iter().map(|known| known.0).collect();
            Err(format!(
                "ambiguous command: {name}, could be: {}",
                names.join(", ")
            ))
        }
    }
}

/// Whether a command makes sense when no server runs yet.
pub fn starts_server(name: &str) -> bool {
    find(name).is_ok_and(|known| matches!(known.0, "new-session" | "start-server"))
}

/// Whether one of the words stands for standard input.
pub fn reads_input(words: &[String]) -> bool {
    let is_reading =
        |name: &str| find(name).is_ok_and(|known| matches!(known.0, "load-buffer" | "source-file"));
    words.first().is_some_and(|name| is_reading(name)) && words.iter().any(|word| word == "-")
}

/// The whole name, by which the commands of a key are compared.
pub fn whole_name(name: &str) -> &str {
    find(name).map_or(name, |known| known.0)
}

impl Server {
    pub fn run(&mut self, context: &Context, id: ClientId, words: &[String]) -> Done {
        let Some((name, words)) = words.split_first() else {
            return Ok(Flow::GoOn);
        };
        let (name, _, options, most, action) = find(name)?;
        let given = Given::parse(name, options, *most, words)?;
        self.changed();
        action(self, context, id, &given)
    }

    fn list_commands(&mut self, _: &Context, id: ClientId, given: &Given) -> Done {
        let wanted = given.words.first().map(|name| find(name)).transpose()?;
        let shown = COMMANDS
            .iter()
            .filter(|known| wanted.is_none_or(|wanted| wanted.0 == known.0));
        let lines = shown.map(|(name, short, options, ..)| {
            let short = if short.is_empty() {
                String::new()
            } else {
                format!(" ({short})")
            };
            let mut text = format!("{name}{short}");
            let mut letters = options.chars().peekable();
            while let Some(letter) = letters.next() {
                let value = if letters.next_if_eq(&':').is_some() {
                    " value"
                } else {
                    ""
                };
                text += &format!(" [-{letter}{value}]");
            }
            text
        });
        let lines: Vec<_> = lines.collect();
        self.say(id, &lines.join("\n"));
        Ok(Flow::GoOn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(words: &str) -> Result<Given, String> {
        let words: Vec<_> = words.split(' ').map(str::to_owned).collect();
        Given::parse("new-session", "AdPs:x:", 2, &words)
    }

    #[test]
    fn options_are_found() {
        let one = given("-dP -s name -x80 -- -c").unwrap();
        assert!(one.has('d') && one.has('P') && !one.has('A'));
        assert_eq!(
            (one.get('s'), one.number('x')),
            (Some("name"), Ok(Some(80)))
        );
        assert_eq!(one.words, ["-c"]);
        assert_eq!(given("-dsname ls -l").unwrap().words, ["ls", "-l"]);
        let error = |words: &str| given(words).err().unwrap();
        assert_eq!(error("-Z"), "command new-session: unknown flag -Z");
        assert_eq!(error("-s"), "command new-session: -s expects an argument");
        assert!(error("a b c").contains("too many arguments (need at most 2)"));
    }

    #[test]
    fn names_can_be_short() {
        assert_eq!(whole_name("ls"), "list-sessions");
        assert_eq!(whole_name("kill-ses"), "kill-session");
        assert_eq!(find("foo").err().unwrap(), "unknown command: foo");
        assert!(
            find("kill")
                .err()
                .unwrap()
                .starts_with("ambiguous command: kill, could be: kill-pane, ")
        );
        let names: Vec<_> = COMMANDS.iter().map(|known| known.0).collect();
        assert!(names.is_sorted());
    }
}
