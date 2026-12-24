//! From text to statements.

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(String),
    Name(String),
    Text(String),
    Sign(&'static str),
    NewLine,
    End,
}

#[derive(Clone, Debug)]
pub enum Place {
    Variable(String),
    Element(String, Box<Expression>),
    Scale,
    InputBase,
    OutputBase,
    Last,
}

#[derive(Clone, Debug)]
pub enum Argument {
    Value(Expression),
    Array(String),
}

#[derive(Clone, Debug)]
pub enum Expression {
    Number(String),
    Get(Place),
    /// The sign is that of the calculation, or empty.
    Set(Place, &'static str, Box<Expression>),
    /// Adds or takes one, and gives the value from before if the last one is set.
    Step(Place, bool, bool),
    Call(String, Vec<Argument>),
    Negate(Box<Expression>),
    Not(Box<Expression>),
    Two(&'static str, Box<Expression>, Box<Expression>),
}

#[derive(Clone, Debug)]
pub enum Printed {
    Text(String),
    Value(Expression),
}

#[derive(Clone, Debug)]
pub enum Statement {
    /// Shown, unless it only sets something.
    Expression(Expression),
    Text(String),
    Print(Vec<Printed>),
    If(Expression, Box<Statement>, Option<Box<Statement>>),
    While(Expression, Box<Statement>),
    For(
        Option<Expression>,
        Option<Expression>,
        Option<Expression>,
        Box<Statement>,
    ),
    Block(Vec<Statement>),
    Break,
    Continue,
    Return(Option<Expression>),
    Halt,
    Define(String, Function),
}

#[derive(Clone, Debug, Default)]
pub struct Function {
    /// Names, and whether they are arrays.
    pub parameters: Vec<(String, bool)>,
    pub locals: Vec<(String, bool)>,
    pub body: Vec<Statement>,
}

const SIGNS: &[&str] = &[
    "++", "--", "&&", "||", "==", "!=", "<=", ">=", "+=", "-=", "*=", "/=", "%=", "^=", "+", "-",
    "*", "/", "%", "^", "=", "<", ">", "!", "(", ")", "[", "]", "{", "}", ",", ";",
];

pub struct Parser {
    text: Vec<char>,
    at: usize,
    pub line: usize,
    next: Token,
    /// `quit` ends everything as soon as it is read.
    pub has_quit: bool,
}

pub struct Wrong(pub String);

type Result<T> = std::result::Result<T, Wrong>;

impl Parser {
    pub fn new(text: &str) -> Self {
        let mut parser = Self {
            text: text.chars().collect(),
            at: 0,
            line: 1,
            next: Token::NewLine,
            has_quit: false,
        };
        parser.next = parser.read();
        parser
    }

    pub fn is_done(&self) -> bool {
        self.next == Token::End || self.has_quit
    }

    fn read(&mut self) -> Token {
        let peek = |parser: &Self, more: usize| parser.text.get(parser.at + more).copied();
        loop {
            match (peek(self, 0), peek(self, 1)) {
                (Some(' ' | '\t' | '\r'), _) => self.at += 1,
                (Some('\\'), Some('\n')) => {
                    self.at += 2;
                    self.line += 1;
                }
                (Some('#'), _) => {
                    while !matches!(peek(self, 0), None | Some('\n')) {
                        self.at += 1;
                    }
                }
                (Some('/'), Some('*')) => {
                    self.at += 2;
                    while self.at < self.text.len()
                        && !(peek(self, 0) == Some('*') && peek(self, 1) == Some('/'))
                    {
                        self.line += usize::from(peek(self, 0) == Some('\n'));
                        self.at += 1;
                    }
                    self.at += 2;
                }
                _ => break,
            }
        }
        let Some(first) = peek(self, 0) else {
            return Token::End;
        };
        let start = self.at;
        match first {
            '\n' => {
                self.at += 1;
                Token::NewLine
            }
            '"' => {
                self.at += 1;
                while !matches!(peek(self, 0), None | Some('"')) {
                    self.line += usize::from(peek(self, 0) == Some('\n'));
                    self.at += 1;
                }
                let text = self.text[start + 1..self.at].iter().collect();
                self.at += 1;
                Token::Text(text)
            }
            '0'..='9' | 'A'..='Z' | '.' => {
                let mut number = String::new();
                while let Some(char) = peek(self, 0) {
                    match char {
                        '\\' if peek(self, 1) == Some('\n') => {
                            self.at += 2;
                            self.line += 1;
                            continue;
                        }
                        '.' if number.contains('.') => break,
                        '0'..='9' | 'A'..='Z' | '.' => number.push(char),
                        _ => break,
                    }
                    self.at += 1;
                }
                if number == "." {
                    Token::Name("last".into())
                } else {
                    Token::Number(number)
                }
            }
            'a'..='z' => {
                while matches!(peek(self, 0), Some('a'..='z' | '0'..='9' | '_')) {
                    self.at += 1;
                }
                Token::Name(self.text[start..self.at].iter().collect())
            }
            _ => {
                let rest: String = self.text[self.at..(self.at + 2).min(self.text.len())]
                    .iter()
                    .collect();
                let sign = SIGNS.iter().find(|sign| rest.starts_with(**sign));
                self.at += sign.map_or(1, |sign| sign.len());
                Token::Sign(sign.copied().unwrap_or("?"))
            }
        }
    }

    fn take(&mut self) -> Token {
        if self.next == Token::NewLine {
            self.line += 1;
        }
        let next = self.read();
        std::mem::replace(&mut self.next, next)
    }

    fn wrong(&self) -> Wrong {
        Wrong(format!("(standard_in) {}: syntax error", self.line))
    }

    fn is(&self, sign: &str) -> bool {
        matches!(&self.next, Token::Sign(next) if *next == sign)
    }

    fn accept(&mut self, sign: &str) -> bool {
        let is_it = self.is(sign);
        if is_it {
            self.take();
        }
        is_it
    }

    fn expect(&mut self, sign: &str) -> Result<()> {
        if self.accept(sign) {
            Ok(())
        } else {
            Err(self.wrong())
        }
    }

    fn skip_lines(&mut self) {
        while self.next == Token::NewLine {
            self.take();
        }
    }

    /// Goes on with the next line after an error.
    pub fn recover(&mut self) {
        while !matches!(self.next, Token::NewLine | Token::End) {
            self.take();
        }
    }

    /// The statements of a line, or of more if a block goes on.
    pub fn line(&mut self) -> Result<Vec<Statement>> {
        let mut statements = Vec::new();
        loop {
            match &self.next {
                Token::End => return Ok(statements),
                Token::NewLine => {
                    self.take();
                    return Ok(statements);
                }
                Token::Sign(";") => {
                    self.take();
                }
                _ => {
                    statements.push(self.statement()?);
                    if self.has_quit {
                        return Ok(statements);
                    }
                    let is_block = matches!(
                        statements.last(),
                        Some(Statement::Block(_) | Statement::Define(..))
                    );
                    let is_over = matches!(self.next, Token::NewLine | Token::End) || self.is(";");
                    if !is_over && !is_block {
                        return Err(self.wrong());
                    }
                }
            }
        }
    }

    fn block(&mut self) -> Result<Vec<Statement>> {
        self.expect("{")?;
        let mut statements = Vec::new();
        loop {
            match &self.next {
                Token::NewLine | Token::Sign(";") => {
                    self.take();
                }
                Token::Sign("}") => {
                    self.take();
                    return Ok(statements);
                }
                Token::End => return Err(self.wrong()),
                _ => statements.push(self.statement()?),
            }
        }
    }

    fn body(&mut self) -> Result<Box<Statement>> {
        self.skip_lines();
        self.statement().map(Box::new)
    }

    fn statement(&mut self) -> Result<Statement> {
        let word = match &self.next {
            Token::Name(name) => name.clone(),
            Token::Text(text) => {
                let text = text.clone();
                self.take();
                return Ok(Statement::Text(text));
            }
            Token::Sign("{") => return Ok(Statement::Block(self.block()?)),
            _ => String::new(),
        };
        let expression = |parser: &mut Self, end: &str| -> Result<Option<Expression>> {
            if parser.accept(end) {
                return Ok(None);
            }
            let expression = parser.expression()?;
            parser.expect(end)?;
            Ok(Some(expression))
        };
        match word.as_str() {
            "if" => {
                self.take();
                self.expect("(")?;
                let condition = expression(self, ")")?.ok_or_else(|| self.wrong())?;
                let then = self.body()?;
                let has_else = |parser: &Self| parser.next == Token::Name("else".into());
                // `else` can come after a semicolon.
                if self.is(";")
                    && self.text[self.at..]
                        .iter()
                        .collect::<String>()
                        .trim_start_matches([' ', '\t'])
                        .starts_with("else")
                {
                    self.take();
                }
                let other = if has_else(self) {
                    self.take();
                    Some(self.body()?)
                } else {
                    None
                };
                Ok(Statement::If(condition, then, other))
            }
            "while" => {
                self.take();
                self.expect("(")?;
                let condition = expression(self, ")")?.ok_or_else(|| self.wrong())?;
                Ok(Statement::While(condition, self.body()?))
            }
            "for" => {
                self.take();
                self.expect("(")?;
                let first = expression(self, ";")?;
                let condition = expression(self, ";")?;
                let step = expression(self, ")")?;
                Ok(Statement::For(first, condition, step, self.body()?))
            }
            "break" | "continue" | "halt" => {
                self.take();
                Ok(match word.as_str() {
                    "break" => Statement::Break,
                    "continue" => Statement::Continue,
                    _ => Statement::Halt,
                })
            }
            "quit" => {
                self.has_quit = true;
                Ok(Statement::Block(Vec::new()))
            }
            "return" => {
                self.take();
                let is_over = matches!(self.next, Token::NewLine | Token::End)
                    || self.is(";")
                    || self.is("}");
                let value = if is_over {
                    None
                } else {
                    Some(self.expression()?)
                };
                Ok(Statement::Return(value))
            }
            "print" => {
                self.take();
                let mut parts = Vec::new();
                loop {
                    parts.push(match &self.next {
                        Token::Text(text) => {
                            let text = text.clone();
                            self.take();
                            Printed::Text(text)
                        }
                        _ => Printed::Value(self.expression()?),
                    });
                    if !self.accept(",") {
                        return Ok(Statement::Print(parts));
                    }
                }
            }
            "define" => {
                self.take();
                let Token::Name(mut name) = self.take() else {
                    return Err(self.wrong());
                };
                // `void` only says that there is no result.
                if name == "void"
                    && let Token::Name(real) = self.next.clone()
                {
                    self.take();
                    name = real;
                }
                self.expect("(")?;
                let mut function = Function {
                    parameters: self.names(")")?,
                    ..Function::default()
                };
                self.expect(")")?;
                self.skip_lines();
                self.expect("{")?;
                while self.next == Token::NewLine || self.is(";") {
                    self.take();
                }
                if self.next == Token::Name("auto".into()) {
                    self.take();
                    function.locals = self.names(";")?;
                }
                loop {
                    match &self.next {
                        Token::NewLine | Token::Sign(";") => {
                            self.take();
                        }
                        Token::Sign("}") => break,
                        Token::End => return Err(self.wrong()),
                        _ => function.body.push(self.statement()?),
                    }
                }
                self.expect("}")?;
                Ok(Statement::Define(name, function))
            }
            _ => Ok(Statement::Expression(self.expression()?)),
        }
    }

    fn names(&mut self, end: &str) -> Result<Vec<(String, bool)>> {
        let mut names = Vec::new();
        while !self.is(end) && self.next != Token::NewLine {
            let _ = self.accept("*");
            let Token::Name(name) = self.take() else {
                return Err(self.wrong());
            };
            let is_array = self.accept("[");
            if is_array {
                self.expect("]")?;
            }
            names.push((name, is_array));
            if !self.accept(",") {
                break;
            }
        }
        Ok(names)
    }

    /// Signs that are not stronger than others come first here: `||` binds the least.
    fn expression(&mut self) -> Result<Expression> {
        self.two(0)
    }

    fn two(&mut self, level: usize) -> Result<Expression> {
        const LEVELS: [&[&str]; 6] = [
            &["||"],
            &["&&"],
            &[],
            &["==", "!=", "<=", ">=", "<", ">"],
            &["+", "-"],
            &["*", "/", "%"],
        ];
        if level == 2 {
            if self.accept("!") {
                return Ok(Expression::Not(Box::new(self.two(2)?)));
            }
            return self.two(3);
        }
        let Some(signs) = LEVELS.get(level) else {
            return self.power();
        };
        let mut left = self.two(level + 1)?;
        while let Token::Sign(sign) = self.next
            && signs.contains(&sign)
        {
            self.take();
            let right = self.two(level + 1)?;
            left = Expression::Two(sign, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn power(&mut self) -> Result<Expression> {
        let base = self.unary()?;
        if self.accept("^") {
            return Ok(Expression::Two(
                "^",
                Box::new(base),
                Box::new(self.power()?),
            ));
        }
        Ok(base)
    }

    fn unary(&mut self) -> Result<Expression> {
        if self.accept("-") {
            return Ok(Expression::Negate(Box::new(self.unary()?)));
        }
        if self.accept("+") {
            return self.unary();
        }
        for (sign, is_up) in [("++", true), ("--", false)] {
            if self.accept(sign) {
                let Expression::Get(place) = self.first()? else {
                    return Err(self.wrong());
                };
                return Ok(Expression::Step(place, is_up, false));
            }
        }
        let value = self.first()?;
        let Expression::Get(place) = value else {
            return Ok(value);
        };
        const SETS: [(&str, &str); 7] = [
            ("=", ""),
            ("+=", "+"),
            ("-=", "-"),
            ("*=", "*"),
            ("/=", "/"),
            ("%=", "%"),
            ("^=", "^"),
        ];
        for (sign, calculation) in SETS {
            if self.accept(sign) {
                return Ok(Expression::Set(
                    place,
                    calculation,
                    Box::new(self.expression()?),
                ));
            }
        }
        for (sign, is_up) in [("++", true), ("--", false)] {
            if self.accept(sign) {
                return Ok(Expression::Step(place, is_up, true));
            }
        }
        Ok(Expression::Get(place))
    }

    fn first(&mut self) -> Result<Expression> {
        match self.next.clone() {
            Token::Number(number) => {
                self.take();
                Ok(Expression::Number(number))
            }
            Token::Sign("(") => {
                self.take();
                let value = self.expression()?;
                self.expect(")")?;
                // Brackets make the value of `(a = 1)` visible.
                Ok(match value {
                    Expression::Set(..) => Expression::Two(
                        "()",
                        Box::new(value),
                        Box::new(Expression::Number("0".into())),
                    ),
                    value => value,
                })
            }
            Token::Name(name) => {
                self.take();
                self.named(name)
            }
            _ => Err(self.wrong()),
        }
    }

    fn named(&mut self, name: String) -> Result<Expression> {
        if self.accept("(") {
            let mut arguments = Vec::new();
            while !self.is(")") {
                let is_array = matches!(self.next, Token::Name(_)) && self.has_empty_brackets();
                if let Token::Name(array) = self.next.clone().clone()
                    && is_array
                {
                    self.take();
                    self.expect("[")?;
                    self.expect("]")?;
                    arguments.push(Argument::Array(array));
                } else {
                    arguments.push(Argument::Value(self.expression()?));
                }
                if !self.accept(",") {
                    break;
                }
            }
            self.expect(")")?;
            return Ok(Expression::Call(name, arguments));
        }
        if self.accept("[") {
            let index = self.expression()?;
            self.expect("]")?;
            return Ok(Expression::Get(Place::Element(name, Box::new(index))));
        }
        Ok(Expression::Get(match name.as_str() {
            "scale" => Place::Scale,
            "ibase" => Place::InputBase,
            "obase" => Place::OutputBase,
            "last" => Place::Last,
            "if" | "while" | "for" | "define" | "else" | "auto" | "return" | "break" | "print" => {
                return Err(self.wrong());
            }
            _ => Place::Variable(name),
        }))
    }

    /// Whether `[]` comes after the next token.
    fn has_empty_brackets(&self) -> bool {
        let mut rest = self.text[self.at..]
            .iter()
            .filter(|char| !matches!(char, ' ' | '\t'));
        rest.next() == Some(&'[') && rest.next() == Some(&']')
    }
}
