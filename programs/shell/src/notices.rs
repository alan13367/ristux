//! Messages that show up at the corner of the screen: what they look like on their way there.
//!
//! The desktop has a socket for them beside its own. Each message is text, with a line for each
//! thing that is not usual, an empty line, the title, and then the body.

use std::{env, io, os::unix::net::UnixDatagram, path::PathBuf};

/// Longer ones are cut off.
pub const MOST_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// The name of an icon, or nothing.
    pub icon: String,
    /// It stays until the user has seen it.
    pub is_critical: bool,
    /// How long it can be seen, if that matters.
    pub millis: Option<u32>,
}

impl Notice {
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        // Nothing may look like another line.
        let line = |text: &str| text.replace(['\n', '\r'], " ");
        if !self.icon.is_empty() {
            text += &format!("icon {}\n", line(&self.icon));
        }
        if self.is_critical {
            text += "critical\n";
        }
        if let Some(millis) = self.millis {
            text += &format!("time {millis}\n");
        }
        text += &format!("\n{}\n{}", line(&self.title), self.body);
        let end = (0..=MOST_BYTES.min(text.len())).rev();
        let end = end.into_iter().find(|end| text.is_char_boundary(*end));
        text.truncate(end.unwrap_or(0));
        text
    }

    /// Nothing if it has no text. Lines that are not known are for later.
    pub fn from_text(text: &str) -> Option<Self> {
        let mut notice = Self::default();
        let mut lines = text.split_inclusive('\n');
        for line in lines.by_ref().map(str::trim_end) {
            match line.split_once(' ').unwrap_or((line, "")) {
                ("", _) => break,
                ("icon", name) => notice.icon = name.into(),
                ("critical", _) => notice.is_critical = true,
                ("time", millis) => notice.millis = millis.parse().ok(),
                _ => {}
            }
        }
        let is_shown = |it: &char| !it.is_control() || *it == '\n';
        notice.title = lines.next()?.trim().chars().filter(is_shown).collect();
        let body: String = lines.collect();
        notice.body = body.trim().chars().filter(is_shown).collect();
        (!notice.title.is_empty() || !notice.body.is_empty()).then_some(notice)
    }

    /// Shows it, on the desktop that this program belongs to. It never waits.
    pub fn send(&self) -> io::Result<()> {
        let socket = UnixDatagram::unbound()?;
        socket.set_nonblocking(true)?;
        socket.send_to(self.to_text().as_bytes(), path()?)?;
        Ok(())
    }
}

fn path() -> io::Result<PathBuf> {
    let missing = || io::Error::new(io::ErrorKind::NotFound, "there is no desktop");
    let directory = env::var_os("XDG_RUNTIME_DIR").ok_or_else(missing)?;
    let mut name = env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into());
    name.push("-notices");
    Ok(PathBuf::from(directory).join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_stay_the_same() {
        let notice = Notice {
            title: "Done".into(),
            body: "All tests\npass: ñ".into(),
            icon: "check".into(),
            is_critical: true,
            millis: Some(1500),
        };
        assert_eq!(Notice::from_text(&notice.to_text()), Some(notice.clone()));
        let plain = Notice {
            title: "icon\ncritical".into(),
            ..Notice::default()
        };
        let read = Notice::from_text(&plain.to_text()).unwrap();
        assert_eq!((&*read.title, read.is_critical), ("icon critical", false));
        assert_eq!(Notice::from_text(""), None);
        assert_eq!(Notice::from_text("\n\u{1b}\n"), None);
        assert_eq!(Notice::from_text("new thing\n\nx").unwrap().title, "x");
    }

    #[test]
    fn long_messages_are_cut_between_characters() {
        let notice = Notice {
            title: "t".into(),
            body: "ñ".repeat(MOST_BYTES),
            ..Notice::default()
        };
        let text = notice.to_text();
        assert!(text.len() <= MOST_BYTES && text.len() > MOST_BYTES - 4);
        assert!(Notice::from_text(&text).unwrap().body.ends_with('ñ'));
    }
}
