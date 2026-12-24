//! What a program looks like after it was read.

use std::rc::Rc;

use ristux_programs::regex::Regex;

/// Where a variable is kept: a number among all, or among those of a function.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Global(usize),
    Local(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Power,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Comparison {
    Less,
    LessOrEqual,
    Equal,
    NotEqual,
    Greater,
    GreaterOrEqual,
}

/// An array: a variable, or an element of another array.
pub struct ArrayName {
    pub place: Place,
    pub path: Vec<Vec<Expression>>,
}

pub enum Target {
    Variable(Place),
    Field(Box<Expression>),
    Element(ArrayName, Vec<Expression>),
}

pub enum Source {
    Input,
    File(Box<Expression>),
    Command(Box<Expression>),
}

pub enum Expression {
    Number(f64),
    Text(Rc<[u8]>),
    /// Stands for a comparison with the line, but not as an argument of `split` and others.
    Regex(Rc<Regex>, Rc<[u8]>),
    Get(Target),
    Set(Box<Target>, Box<Self>),
    /// Adds text to the end of a variable, which must not copy all of it each time.
    Extend(Place, Vec<Self>),
    Change(Box<Target>, Operator, Box<Self>),
    /// Adds a number, and gives the new value or the old one.
    Step(Box<Target>, f64, bool),
    Condition(Box<Self>, Box<Self>, Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Not(Box<Self>),
    Negate(Box<Self>),
    ToNumber(Box<Self>),
    Calculate(Operator, Box<Self>, Box<Self>),
    Compare(Comparison, Box<Self>, Box<Self>),
    Join(Vec<Self>),
    Match(bool, Box<Self>, Box<Self>),
    In(Vec<Self>, ArrayName),
    Call(usize, Vec<Self>),
    Builtin(&'static str, Vec<Self>),
    GetLine(Option<Box<Target>>, Source),
    Group(Box<Self>),
}

pub enum Redirect {
    File(Expression),
    Append(Expression),
    Pipe(Expression),
}

pub enum Statement {
    Expression(Expression),
    Print(Vec<Expression>, Option<Redirect>),
    Printf(Vec<Expression>, Option<Redirect>),
    If(Expression, Box<Self>, Option<Box<Self>>),
    While(Expression, Box<Self>),
    Do(Box<Self>, Expression),
    For(
        Option<Box<Self>>,
        Option<Expression>,
        Option<Box<Self>>,
        Box<Self>,
    ),
    ForIn(Place, ArrayName, Box<Self>),
    /// The value, and for each case what it compares with (nothing for `default`).
    Switch(Expression, Vec<(Option<Expression>, Vec<Self>)>),
    Block(Vec<Self>),
    Next,
    NextFile,
    Exit(Option<Expression>),
    Return(Option<Expression>),
    Break,
    Continue,
    Delete(ArrayName, Option<Vec<Expression>>),
}

pub enum Pattern {
    Always,
    When(Expression),
    Between(Expression, Expression),
}

pub struct Rule {
    pub pattern: Pattern,
    /// Without one, the line is printed.
    pub action: Option<Statement>,
}

#[derive(Default)]
pub struct Function {
    pub name: Rc<str>,
    pub parameters: usize,
    pub body: Vec<Statement>,
}

#[derive(Default)]
pub struct Program {
    pub begin: Vec<Statement>,
    pub begin_file: Vec<Statement>,
    pub rules: Vec<Rule>,
    pub end_file: Vec<Statement>,
    pub end: Vec<Statement>,
    pub functions: Vec<Function>,
    /// The names of all global variables.
    pub globals: Vec<Rc<str>>,
}
