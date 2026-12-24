//! What commands look like after they were read.

use std::{cell::OnceCell, rc::Rc};

pub type List = Vec<AndOr>;

/// Pipelines that depend on each other, such as `a && b || c`.
#[derive(Debug)]
pub struct AndOr {
    pub first: Pipeline,
    /// Whether the next one runs after a success, or after a failure.
    pub rest: Vec<(bool, Pipeline)>,
    pub in_background: bool,
}

#[derive(Debug)]
pub struct Pipeline {
    pub is_negated: bool,
    pub time: Option<TimeFormat>,
    pub commands: Vec<Command>,
}

#[derive(Clone, Copy, Debug)]
pub enum TimeFormat {
    Usual,
    Posix,
}

#[derive(Debug)]
pub struct Command {
    pub kind: Kind,
    pub redirects: Vec<Redirect>,
    pub line: u32,
}

#[derive(Debug)]
pub enum Kind {
    Simple(Simple),
    Group(List),
    Subshell(List),
    /// Conditions with what follows, and what happens otherwise.
    If(Vec<(List, List)>, Option<List>),
    /// `while`, or `until` if the flag is set.
    Loop(List, bool, List),
    /// The name, the words, and the body. Without words, those of the caller are used.
    For(Rc<str>, Option<Vec<Word>>, List),
    ForArithmetic(Box<[Word; 3]>, List),
    Select(Rc<str>, Option<Vec<Word>>, List),
    Case(Word, Vec<CaseItem>),
    Arithmetic(Word),
    Test(Test),
    Function(Rc<str>, Rc<Command>),
    Coprocess(Rc<str>, Box<Command>),
}

#[derive(Debug)]
pub struct CaseItem {
    pub patterns: Vec<Word>,
    pub body: List,
    pub end: CaseEnd,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CaseEnd {
    /// `;;`
    Stop,
    /// `;&`: goes on with the next commands.
    FallThrough,
    /// `;;&`: tests the next patterns.
    Continue,
}

#[derive(Debug, Default)]
pub struct Simple {
    pub assignments: Vec<Assignment>,
    pub arguments: Vec<Argument>,
}

#[derive(Debug)]
pub enum Argument {
    Word(Word),
    /// For commands such as `declare`.
    Assignment(Assignment),
}

#[derive(Debug)]
pub struct Assignment {
    pub name: Rc<str>,
    pub index: Option<Word>,
    pub appends: bool,
    pub value: AssignedValue,
}

#[derive(Debug)]
pub enum AssignedValue {
    Text(Word),
    /// Values, with their keys if they have some, and whether they are added to old ones.
    Array(Vec<(Option<(Word, bool)>, Word)>),
}

#[derive(Debug)]
pub struct Redirect {
    pub file: Option<Descriptor>,
    pub kind: RedirectKind,
}

#[derive(Debug)]
pub enum Descriptor {
    Number(i32),
    /// `{name}`: the shell chooses a number, and puts it there. Can have an index.
    Variable(Rc<str>),
}

#[derive(Debug)]
pub enum RedirectKind {
    Read(Word),
    Write(Word),
    /// `>|`: replaces files, whatever `set -C` says.
    Replace(Word),
    Append(Word),
    ReadWrite(Word),
    /// `<&`
    CopyInput(Word),
    /// `>&`
    CopyOutput(Word),
    /// `&>`, or `&>>` if the flag is set.
    Both(Word, bool),
    Text(HereText),
    Line(Word),
}

/// The text of a `<<`, which comes after the rest of the line.
#[derive(Clone, Debug)]
pub struct HereText {
    pub word: Rc<OnceCell<Word>>,
    pub delimiter: Rc<[u8]>,
    pub is_quoted: bool,
    pub strips_tabs: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Word {
    pub parts: Vec<Part>,
    /// How it was written.
    pub source: Rc<[u8]>,
    /// Whether there may be something such as `{a,b}`.
    pub has_braces: bool,
}

#[derive(Clone, Debug)]
pub enum Part {
    /// Text where characters such as `*` have a meaning.
    Text(Vec<u8>),
    /// Text that means only itself.
    Quoted(Vec<u8>),
    DoubleQuoted(Vec<Self>),
    Parameter(Box<Parameter>),
    Command(Rc<List>),
    Arithmetic(Vec<Self>),
    /// `<(...)`, or `>(...)` if the flag is set.
    Process(Rc<List>, bool),
    /// `~`, or `~name`.
    Home(Vec<u8>),
}

#[derive(Clone, Debug)]
pub struct Parameter {
    pub name: Name,
    pub index: Option<Index>,
    /// `${!name}`: the value is the name of the variable.
    pub is_indirect: bool,
    pub operation: Operation,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Name {
    Variable(Rc<str>),
    Position(usize),
    /// Such as `$?`.
    Special(u8),
}

#[derive(Clone, Debug)]
pub enum Index {
    /// `[@]`
    All,
    /// `[*]`
    Joined,
    One(Word),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Anchor {
    Anywhere,
    Start,
    End,
}

#[derive(Clone, Debug)]
pub enum Operation {
    Get,
    Length,
    /// `-`, `=`, `?`, or `+`, whether empty counts as unset, and the word.
    Default(u8, bool, Word),
    /// Whether the end is removed, whether as much as possible, and the pattern.
    Remove(bool, bool, Word),
    Replace {
        pattern: Word,
        new: Option<Word>,
        all: bool,
        anchor: Anchor,
    },
    Slice(Word, Option<Word>),
    /// `^` for capitals, `,` for small letters, or `~` for the other one, whether for all
    /// characters, and which ones.
    Case(u8, bool, Word),
    /// `${name@Q}` and others.
    Transform(u8),
    /// `${!prefix*}`, or with `@` if the flag is set.
    Names(bool),
    /// `${!name[@]}`
    Keys(bool),
    /// Something that has no meaning, with the error for it.
    Bad(Rc<str>),
}

/// What stands between `[[` and `]]`.
#[derive(Debug)]
pub enum Test {
    Word(Word),
    Unary(u8, Word),
    Binary(TestOperator, Word, Word),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TestOperator {
    Matches,
    MatchesNot,
    MatchesRegex,
    Before,
    After,
    /// Such as `-eq`.
    Other(&'static str),
}
