//! What counts as wrong space in a line, as `core.whitespace` says.

use gix::bstr::ByteSlice;

use crate::repository::Git;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rule {
    pub at_end: bool,
    pub at_end_of_file: bool,
    pub before_tab: bool,
    pub indent_without_tab: bool,
    pub tab_in_indent: bool,
    pub allows_return: bool,
    pub tab: usize,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            at_end: true,
            at_end_of_file: true,
            before_tab: true,
            indent_without_tab: false,
            tab_in_indent: false,
            allows_return: false,
            tab: 8,
        }
    }
}

/// Whether nothing but space is in a line.
pub fn is_blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

impl Rule {
    pub fn of(git: Option<&Git>) -> Self {
        let text = git.and_then(|git| git.setting("core.whitespace"));
        text.map(|text| Self::read(&text)).unwrap_or_default()
    }

    fn read(text: &str) -> Self {
        let mut rule = Self::default();
        for word in text.split([',', ' ', '\t']).filter(|word| !word.is_empty()) {
            let (name, is_on) = match word.strip_prefix('-') {
                Some(name) => (name, false),
                None => (word, true),
            };
            if let Some(width) = name.strip_prefix("tabwidth=") {
                let width = width.parse().ok();
                rule.tab = width
                    .filter(|width| (1..64).contains(width))
                    .unwrap_or(rule.tab);
                continue;
            }
            let is = |whole: &str| !name.is_empty() && whole.starts_with(name);
            if is("trailing-space") {
                rule.at_end = is_on;
                rule.at_end_of_file = is_on;
            } else if is("space-before-tab") {
                rule.before_tab = is_on;
            } else if is("indent-with-non-tab") {
                rule.indent_without_tab = is_on;
            } else if is("cr-at-eol") {
                rule.allows_return = is_on;
            } else if is("blank-at-eol") {
                rule.at_end = is_on;
            } else if is("blank-at-eof") {
                rule.at_end_of_file = is_on;
            } else if is("tab-in-indent") {
                rule.tab_in_indent = is_on;
            }
        }
        rule
    }

    /// The line without its end, and that end.
    fn parts<'a>(&self, line: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        let mut len = line.len();
        if line.ends_with(b"\n") {
            len -= 1;
        }
        if self.allows_return && line[..len].ends_with(b"\r") {
            len -= 1;
        }
        line.split_at(len)
    }

    /// What is wrong with a line, or nothing.
    pub fn check(&self, line: &[u8]) -> Option<String> {
        let (text, _) = self.parts(line);
        let mut wrong = Vec::new();
        let text = match self.at_end {
            true => {
                let end = text.iter().rposition(|byte| !byte.is_ascii_whitespace());
                &text[..end.map_or(0, |end| end + 1)]
            }
            false => text,
        };
        if text.len() < self.parts(line).0.len() {
            wrong.push("trailing whitespace");
        }
        let (mut after_tab, mut end) = (0, 0);
        let (mut has_space, mut has_tab) = (false, false);
        for byte in text {
            match byte {
                b' ' => {}
                b'\t' => {
                    has_space |= after_tab < end;
                    has_tab = true;
                    after_tab = end + 1;
                }
                _ => break,
            }
            end += 1;
        }
        if self.before_tab && has_space {
            wrong.push("space before tab in indent");
        }
        if self.indent_without_tab && end - after_tab >= self.tab {
            wrong.push("indent with spaces");
        }
        if self.tab_in_indent && has_tab {
            wrong.push("tab in indent");
        }
        (!wrong.is_empty()).then(|| wrong.join(", "))
    }

    /// The line as it should be.
    pub fn fix(&self, line: &[u8]) -> Vec<u8> {
        let (mut text, end) = self.parts(line);
        if self.at_end {
            let last = text.iter().rposition(|byte| !byte.is_ascii_whitespace());
            text = &text[..last.map_or(0, |last| last + 1)];
        }
        let is_indent = |byte: &u8| matches!(byte, b' ' | b'\t');
        let len = text.iter().take_while(|byte| is_indent(byte)).count();
        let (indent, rest) = text.split_at(len);
        let last_tab = indent.rfind_byte(b'\t').map_or(0, |at| at + 1);
        let has_long_spaces = self.indent_without_tab && len - last_tab >= self.tab;
        let has_space_before = self.before_tab && indent[..last_tab].contains(&b' ');
        let mut fixed = Vec::new();
        if has_long_spaces || has_space_before {
            let changed = if self.indent_without_tab {
                len
            } else {
                last_tab
            };
            let mut spaces = 0;
            for byte in &indent[..changed] {
                if *byte == b'\t' {
                    fixed.push(b'\t');
                    spaces = 0;
                    continue;
                }
                spaces += 1;
                if spaces == self.tab {
                    fixed.push(b'\t');
                    spaces = 0;
                }
            }
            fixed.extend(std::iter::repeat_n(b' ', spaces));
            fixed.extend_from_slice(&indent[changed..]);
        } else if self.tab_in_indent && last_tab > 0 {
            for byte in indent {
                let count = match byte {
                    b'\t' => self.tab - fixed.len() % self.tab,
                    _ => 1,
                };
                fixed.extend(std::iter::repeat_n(b' ', count));
            }
        } else {
            fixed.extend_from_slice(indent);
        }
        fixed.extend_from_slice(rest);
        fixed.extend_from_slice(end);
        fixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_space_is_found_and_fixed() {
        let rule = Rule::default();
        assert_eq!(rule.check(b"a b\n"), None);
        assert_eq!(rule.check(b"a \n").unwrap(), "trailing whitespace");
        assert_eq!(
            rule.check(b"  \ta\n").unwrap(),
            "space before tab in indent"
        );
        assert_eq!(rule.check(b"a\r\n").unwrap(), "trailing whitespace");
        assert_eq!(rule.fix(b"  \ta \n"), b"\ta\n");
        assert_eq!(rule.fix(b"         \ta"), b"\t\ta");
        assert_eq!(rule.fix(b"\t  a\n"), b"\t  a\n");
    }

    #[test]
    fn rules_are_read() {
        let rule = Rule::read("-trailing-space,indent-with-non-tab,tabwidth=4");
        assert_eq!(rule.check(b"a \n"), None);
        assert_eq!(rule.check(b"    a").unwrap(), "indent with spaces");
        assert_eq!(rule.fix(b"     a"), b"\t a");
        let rule = Rule::read("cr-at-eol,tab-in-indent");
        assert_eq!(rule.check(b"a\r\n"), None);
        assert_eq!(rule.fix(b"\t a\r\n"), b"         a\r\n");
    }
}
