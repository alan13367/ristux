//! Stands in for the C library of the same name, as far as `findutils` needs it.
use ristux_regex::{Options, Regex as Inner, Syntax as Kind};

#[derive(Debug)]
pub struct Error(String);
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexOptions(u32);
impl RegexOptions {
    pub const REGEX_OPTION_NONE: Self = Self(0);
    pub const REGEX_OPTION_IGNORECASE: Self = Self(1);
}
impl std::ops::BitOr for RegexOptions {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

pub struct Syntax(Kind);
static BASIC: Syntax = Syntax(Kind::Basic);
static EXTENDED: Syntax = Syntax(Kind::Extended);
impl Syntax {
    pub fn emacs() -> &'static Self {
        &BASIC
    }
    pub fn grep() -> &'static Self {
        &BASIC
    }
    pub fn posix_basic() -> &'static Self {
        &BASIC
    }
    pub fn posix_extended() -> &'static Self {
        &EXTENDED
    }
    pub fn options(&self) -> RegexOptions {
        RegexOptions::REGEX_OPTION_NONE
    }
}
pub struct Regex(Inner);
impl std::fmt::Debug for Regex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Regex")
    }
}
impl Regex {
    pub fn with_options(
        pattern: &str,
        options: RegexOptions,
        syntax: &Syntax,
    ) -> Result<Self, Error> {
        let options = Options {
            syntax: syntax.0,
            ignore_case: options.0 & 1 != 0,
            whole: true,
            ..Options::default()
        };
        Inner::new(pattern.as_bytes(), options)
            .map(Self)
            .map_err(Error)
    }
    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text.as_bytes())
    }
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        self.0.find_at(text.as_bytes(), 0)
    }
}
