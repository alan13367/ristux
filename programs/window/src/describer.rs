//! Says in words what the window shows, when the desktop asks. See `describer.xml`.

use std::fmt::Write;

#[allow(
    dead_code,
    non_camel_case_types,
    unused_imports,
    unused_unsafe,
    unused_variables,
    non_upper_case_globals,
    clippy::all
)]
mod generated {
    pub mod client {
        use wayland_client::{self, protocol::*};
        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./describer.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_client_code!("./describer.xml");
    }
}

pub use generated::client::ristux_describer_v1::{self, RistuxDescriberV1};

/// Longer answers are cut off, at the end of a line.
const LONGEST: usize = 256 << 10;

/// What a window shows, for somebody who cannot see it.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Description(String);

impl Description {
    /// Adds something at a place of the window: what it is, what it says, and more about it in a few
    /// words, such as `focused`.
    pub fn add(
        &mut self,
        (x, y): (i32, i32),
        (width, height): (i32, i32),
        kind: &str,
        text: &str,
        more: &str,
    ) {
        let start = self.0.len();
        let _ = write!(self.0, "{x} {y} {width} {height} {kind} \"");
        // One line stays one, and the quotes at its end are the last ones.
        for character in text.trim().chars() {
            match character {
                '"' => self.0.push('\''),
                it if it.is_control() => self.0.push(' '),
                it => self.0.push(it),
            }
        }
        self.0.push('"');
        if !more.is_empty() {
            let _ = write!(self.0, " {more}");
        }
        self.0.push('\n');
        if self.0.len() > LONGEST {
            self.0.truncate(start);
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_one_line() {
        let mut all = Description::default();
        all.add((1, -2), (3, 4), "button", " Say \"yes\"\nnow ", "focused");
        all.add((0, 0), (9, 9), "text", "", "");
        assert_eq!(
            all.as_str(),
            "1 -2 3 4 button \"Say 'yes' now\" focused\n0 0 9 9 text \"\"\n"
        );
        all.add((0, 0), (9, 9), "text", &"x".repeat(LONGEST), "");
        assert_eq!(all.as_str().lines().count(), 2);
    }
}
