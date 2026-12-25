//! The options with their usual values, and the usual keys.

use std::collections::BTreeMap;

use crate::words;

/// Those that change something here.
const OPTIONS: &[(&str, &str)] = &[
    ("automatic-rename", "on"),
    ("base-index", "0"),
    ("buffer-limit", "50"),
    ("default-command", ""),
    ("default-shell", ""),
    ("default-size", "80x24"),
    ("history-limit", "2000"),
    ("message-style", "bg=yellow,fg=black"),
    ("pane-active-border-style", "fg=green"),
    ("pane-base-index", "0"),
    ("pane-border-style", "default"),
    ("prefix", "C-b"),
    ("remain-on-exit", "off"),
    ("renumber-windows", "off"),
    ("status", "on"),
    ("status-left", "[#{session_name}] "),
    ("status-right", "\"#{=21:pane_title}\" %H:%M %d-%b-%y"),
    ("status-style", "bg=green,fg=black"),
    (
        "window-status-current-format",
        "#I:#W#{?window_flags,#{window_flags}, }",
    ),
    ("window-status-current-style", "default"),
    (
        "window-status-format",
        "#I:#W#{?window_flags,#{window_flags}, }",
    ),
    ("window-status-separator", " "),
    ("window-status-style", "default"),
];

/// Those that many configurations have. They are kept, but change nothing.
const WITHOUT_EFFECT: &[(&str, &str)] = &[
    ("activity-action", "other"),
    ("aggressive-resize", "off"),
    ("allow-passthrough", "off"),
    ("allow-rename", "off"),
    ("bell-action", "any"),
    ("clock-mode-style", "24"),
    ("copy-mode-match-style", "bg=cyan,fg=black"),
    ("default-terminal", "tmux-256color"),
    ("destroy-unattached", "off"),
    ("detach-on-destroy", "on"),
    ("display-panes-time", "1000"),
    ("display-time", "750"),
    ("escape-time", "10"),
    ("exit-empty", "on"),
    ("exit-unattached", "off"),
    ("extended-keys", "off"),
    ("focus-events", "off"),
    ("lock-after-time", "0"),
    ("main-pane-height", "24"),
    ("main-pane-width", "80"),
    ("mode-keys", "emacs"),
    ("mode-style", "bg=yellow,fg=black"),
    ("monitor-activity", "off"),
    ("monitor-bell", "on"),
    ("mouse", "off"),
    ("pane-border-format", ""),
    ("pane-border-lines", "single"),
    ("pane-border-status", "off"),
    ("prefix2", "None"),
    ("repeat-time", "500"),
    ("set-clipboard", "external"),
    ("set-titles", "off"),
    ("set-titles-string", "#S:#I:#W"),
    ("status-interval", "15"),
    ("status-justify", "left"),
    ("status-keys", "emacs"),
    ("status-left-length", "10"),
    ("status-position", "bottom"),
    ("status-right-length", "40"),
    ("synchronize-panes", "off"),
    ("terminal-features", ""),
    ("terminal-overrides", ""),
    ("update-environment", ""),
    ("visual-activity", "off"),
    ("visual-bell", "off"),
    ("window-size", "latest"),
    ("window-status-activity-style", "reverse"),
    ("window-status-bell-style", "reverse"),
    ("window-style", "default"),
    ("wrap-search", "on"),
    ("xterm-keys", "on"),
];

/// Those that belong to a window, also when nobody says so.
const OF_WINDOWS: &[&str] = &[
    "automatic-rename",
    "mode-keys",
    "mode-style",
    "monitor-activity",
    "pane-active-border-style",
    "pane-base-index",
    "pane-border-style",
    "remain-on-exit",
    "synchronize-panes",
    "window-status-current-format",
    "window-status-current-style",
    "window-status-format",
    "window-status-style",
];

const BINDINGS: &str = r##"
bind C-b send-prefix
bind c new-window
bind n next-window
bind p previous-window
bind l last-window
bind w list-windows
bind s list-sessions
bind & confirm-before -p "kill-window #W? (y/n)" kill-window
bind x confirm-before -p "kill-pane #P? (y/n)" kill-pane
bind , command-prompt -p "(rename-window)" -I "#W" "rename-window -- \"%%\""
bind '$' command-prompt -p "(rename-session)" -I "#S" "rename-session -- \"%%\""
bind "'" command-prompt -p "index" "select-window -t \":%%\""
bind : command-prompt
bind ? list-keys
bind d detach-client
bind r refresh-client
bind i display-message
bind '"' split-window
bind % split-window -h
bind o select-pane -t :.+
bind ; last-pane
bind ! break-pane
bind z resize-pane -Z
bind '{' swap-pane -U
bind '}' swap-pane -D
bind Space next-layout
bind M-1 select-layout even-horizontal
bind M-2 select-layout even-vertical
bind M-3 select-layout main-horizontal
bind M-4 select-layout main-vertical
bind M-5 select-layout tiled
bind Up select-pane -U
bind Down select-pane -D
bind Left select-pane -L
bind Right select-pane -R
bind C-Up resize-pane -U
bind C-Down resize-pane -D
bind C-Left resize-pane -L
bind C-Right resize-pane -R
bind M-Up resize-pane -U 5
bind M-Down resize-pane -D 5
bind M-Left resize-pane -L 5
bind M-Right resize-pane -R 5
bind [ copy-mode
bind PageUp copy-mode -u
bind ] paste-buffer -p
bind '#' list-buffers
bind - delete-buffer
bind ( switch-client -p
bind ) switch-client -n
bind L switch-client -l
"##;

pub fn usual() -> BTreeMap<String, String> {
    let all = OPTIONS.iter().chain(WITHOUT_EFFECT);
    all.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub fn is_of_window(name: &str) -> bool {
    OF_WINDOWS.contains(&name)
}

/// The usual value, if there is such an option. Everybody can add those that start with `@`.
pub fn is_known(name: &str) -> bool {
    let mut all = OPTIONS.iter().chain(WITHOUT_EFFECT);
    name.starts_with('@') || all.any(|(known, _)| *known == name)
}

/// By whether the prefix comes before, and the key.
pub type Bindings = BTreeMap<(bool, String), Vec<Vec<String>>>;

pub fn bindings() -> Bindings {
    let mut bindings = BTreeMap::new();
    for line in BINDINGS.lines() {
        // The key can be a letter that separates commands.
        let Some((key, command)) = line
            .strip_prefix("bind ")
            .and_then(|rest| rest.split_once(' '))
        else {
            continue;
        };
        let key = match key.as_bytes() {
            [b'\'' | b'"', _, b'\'' | b'"'] => &key[1..2],
            _ => key,
        };
        if let Ok(commands) = words::parse(command) {
            bindings.insert((true, crate::keys::normal(key)), commands);
        }
    }
    for number in 0..10 {
        let command = vec![
            "select-window".to_owned(),
            "-t".to_owned(),
            format!(":={number}"),
        ];
        bindings.insert((true, number.to_string()), vec![command]);
    }
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_commands() {
        let bindings = bindings();
        let of = |key: &str| bindings[&(true, key.to_owned())].clone();
        assert_eq!(bindings.len(), BINDINGS.trim().lines().count() + 10);
        assert_eq!(of("\""), [["split-window"]]);
        assert_eq!(of("'")[0][0], "command-prompt");
        assert_eq!(of(";"), [["last-pane"]]);
        assert_eq!(of("#"), [["list-buffers"]]);
        assert_eq!(of("PageUp"), [["copy-mode", "-u"]]);
        assert_eq!(
            of(","),
            [[
                "command-prompt",
                "-p",
                "(rename-window)",
                "-I",
                "#W",
                "rename-window -- \"%%\""
            ]]
        );
    }
}
