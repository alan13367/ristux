//! Reads a program.

use std::{collections::HashMap, rc::Rc};

use ristux_programs::regex::{Options, Regex, Syntax};

use crate::{
    lex::{self, Token},
    run::NAMES,
    tree::{
        ArrayName, Comparison, Expression, Function, Operator, Pattern, Place, Program, Redirect,
        Rule, Source, Statement, Target,
    },
};

type Result<T> = std::result::Result<T, String>;

/// Builds a regular expression with the escapes that only awk has.
pub fn regex(pattern: &[u8], ignore_case: bool) -> Result<Rc<Regex>> {
    let mut text = Vec::with_capacity(pattern.len());
    let mut bytes = pattern.iter();
    while let Some(byte) = bytes.next() {
        text.push(*byte);
        if *byte == b'\\' {
            match bytes.next() {
                Some(b'y') => text.push(b'b'),
                Some(b'b') => text.extend(b"x08"),
                Some(byte) => text.push(*byte),
                // It means itself.
                None => text.push(b'\\'),
            }
        }
    }
    let options = Options {
        syntax: Syntax::Extended,
        ignore_case,
        has_escapes: true,
        escapes_in_brackets: true,
        ..Options::default()
    };
    let shown = || String::from_utf8_lossy(pattern).into_owned();
    Regex::new(&text, options)
        .map(Rc::new)
        .map_err(|err| format!("{err}: /{}/", shown()))
}

pub struct Parser {
    tokens: Vec<Token>,
    lines: Vec<u32>,
    at: usize,
    program: Program,
    globals: HashMap<Rc<str>, usize>,
    /// The parameters of the function that is being read.
    locals: Vec<Rc<str>>,
    functions: HashMap<Rc<str>, usize>,
    /// Which functions have a body, and where the others were called.
    defined: Vec<Option<u32>>,
    /// Whether `>` compares, which it does not after `print`.
    no_greater: bool,
    depth: usize,
}

/// The place in the program with the words around it, for messages.
fn show(token: &Token) -> String {
    match token {
        Token::Number(value) => value.to_string(),
        Token::Text(text) => format!("\"{}\"", String::from_utf8_lossy(text)),
        Token::Regex(text) => format!("/{}/", String::from_utf8_lossy(text)),
        Token::Name(name) | Token::Call(name) => name.to_string(),
        Token::Builtin(name) | Token::Word(name) | Token::Sign(name) => (*name).to_owned(),
        Token::Line => String::from("newline"),
        Token::End => String::from("end of the program"),
    }
}

/// Reads a program. The names at the beginning get the first places.
pub fn parse(text: &[u8], names: &[&str]) -> Result<Program> {
    let error = |(line, err)| format!("line {line}: {err}");
    let source = lex::split(text).map_err(error)?;
    let mut parser = Parser {
        tokens: source.tokens,
        lines: source.lines,
        at: 0,
        program: Program::default(),
        globals: HashMap::new(),
        locals: Vec::new(),
        functions: HashMap::new(),
        defined: Vec::new(),
        no_greater: false,
        depth: 0,
    };
    for name in names {
        parser.global(&Rc::from(*name));
    }
    let result = parser.program();
    let line = parser.lines[parser.at.min(parser.lines.len() - 1)];
    result.map_err(|err| error((line, err)))?;
    Ok(parser.program)
}

impl Parser {
    fn global(&mut self, name: &Rc<str>) -> usize {
        if let Some(place) = self.globals.get(name) {
            return *place;
        }
        let place = self.program.globals.len();
        self.globals.insert(Rc::clone(name), place);
        self.program.globals.push(Rc::clone(name));
        place
    }

    fn place(&mut self, name: &Rc<str>) -> Place {
        match self.locals.iter().position(|local| local == name) {
            Some(local) => Place::Local(local),
            None => Place::Global(self.global(name)),
        }
    }

    fn function(&mut self, name: &Rc<str>) -> usize {
        if let Some(function) = self.functions.get(name) {
            return *function;
        }
        let function = self.program.functions.len();
        self.functions.insert(Rc::clone(name), function);
        self.program.functions.push(Function {
            name: Rc::clone(name),
            ..Function::default()
        });
        self.defined.push(Some(self.lines[self.at]));
        function
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.at.min(self.tokens.len() - 1)]
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        self.at += 1;
        token
    }

    fn is_sign(&self, sign: &str) -> bool {
        matches!(self.peek(), Token::Sign(found) if *found == sign)
    }

    fn is_word(&self, word: &str) -> bool {
        matches!(self.peek(), Token::Word(found) if *found == word)
    }

    fn takes(&mut self, sign: &str) -> bool {
        let is_there = self.is_sign(sign);
        self.at += usize::from(is_there);
        is_there
    }

    fn takes_word(&mut self, word: &str) -> bool {
        let is_there = self.is_word(word);
        self.at += usize::from(is_there);
        is_there
    }

    fn unexpected<T>(&self) -> Result<T> {
        Err(format!("syntax error at or near {}", show(self.peek())))
    }

    fn expect(&mut self, sign: &str) -> Result<()> {
        if self.takes(sign) {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    fn skip_lines(&mut self) {
        while *self.peek() == Token::Line {
            self.at += 1;
        }
    }

    fn skip_ends(&mut self) {
        while *self.peek() == Token::Line || self.is_sign(";") {
            self.at += 1;
        }
    }

    fn program(&mut self) -> Result<()> {
        loop {
            self.skip_ends();
            if *self.peek() == Token::End {
                break;
            }
            self.item()?;
            // Rules on one line need no `;` between them after a block.
            let is_end = matches!(self.peek(), Token::Line | Token::End) || self.is_sign(";");
            let after_block = matches!(self.tokens.get(self.at - 1), Some(Token::Sign("}")));
            if !is_end && !after_block {
                return self.unexpected();
            }
        }
        for (function, line) in self.program.functions.iter().zip(&self.defined) {
            if let Some(line) = line {
                self.at = self
                    .lines
                    .iter()
                    .position(|other| other == line)
                    .unwrap_or(0);
                return Err(format!(
                    "function `{}' is called but never defined",
                    function.name
                ));
            }
        }
        Ok(())
    }

    fn item(&mut self) -> Result<()> {
        if self.takes_word("function") {
            return self.definition();
        }
        for (word, is_file) in [
            ("BEGIN", false),
            ("END", false),
            ("BEGINFILE", true),
            ("ENDFILE", true),
        ] {
            if self.takes_word(word) {
                if !self.is_sign("{") {
                    return self.unexpected();
                }
                let block = self.block()?;
                let list = match (word.starts_with('B'), is_file) {
                    (true, false) => &mut self.program.begin,
                    (false, false) => &mut self.program.end,
                    (true, true) => &mut self.program.begin_file,
                    (false, true) => &mut self.program.end_file,
                };
                list.push(block);
                return Ok(());
            }
        }
        let mut pattern = Pattern::Always;
        if !self.is_sign("{") {
            let first = self.expression()?;
            pattern = if self.takes(",") {
                self.skip_lines();
                Pattern::Between(first, self.expression()?)
            } else {
                Pattern::When(first)
            };
        }
        let action = match self.is_sign("{") {
            true => Some(self.block()?),
            false => None,
        };
        self.program.rules.push(Rule { pattern, action });
        Ok(())
    }

    fn definition(&mut self) -> Result<()> {
        let (Token::Name(name) | Token::Call(name)) = self.next() else {
            self.at -= 1;
            return self.unexpected();
        };
        let function = self.function(&name);
        if self.defined[function].take().is_none() {
            return Err(format!("function name `{name}' previously defined"));
        }
        self.expect("(")?;
        let mut parameters = Vec::new();
        while !self.takes(")") {
            self.skip_lines();
            let Token::Name(name) = self.next() else {
                self.at -= 1;
                return self.unexpected();
            };
            parameters.push(name);
            self.skip_lines();
            if !self.is_sign(")") {
                self.expect(",")?;
            }
        }
        self.skip_lines();
        self.program.functions[function].parameters = parameters.len();
        self.locals = parameters;
        let body = self.block();
        self.locals.clear();
        self.program.functions[function].body = vec![body?];
        Ok(())
    }

    fn block(&mut self) -> Result<Statement> {
        self.expect("{")?;
        let mut statements = Vec::new();
        loop {
            self.skip_ends();
            if self.takes("}") {
                return Ok(Statement::Block(statements));
            }
            statements.push(self.statement()?);
        }
    }

    /// Makes sure that a statement ends here.
    fn end_statement(&mut self) -> Result<()> {
        if self.is_sign("}") || matches!(self.peek(), Token::End) {
            return Ok(());
        }
        if self.takes(";") || *self.peek() == Token::Line {
            self.skip_lines();
            return Ok(());
        }
        self.unexpected()
    }

    /// The statement after `if (...)` and others, which can be on the next line, or empty.
    fn body(&mut self) -> Result<Statement> {
        self.skip_lines();
        if self.takes(";") {
            return Ok(Statement::Block(Vec::new()));
        }
        self.statement()
    }

    fn condition(&mut self) -> Result<Expression> {
        self.expect("(")?;
        let condition = self.expression()?;
        self.skip_lines();
        self.expect(")")?;
        Ok(condition)
    }

    fn statement(&mut self) -> Result<Statement> {
        self.depth += 1;
        if self.depth > 500 {
            return Err(String::from("the program is nested too deep"));
        }
        let statement = self.statement_inside();
        self.depth -= 1;
        statement
    }

    fn statement_inside(&mut self) -> Result<Statement> {
        if self.is_sign("{") {
            let block = self.block()?;
            return Ok(block);
        }
        let Token::Word(word) = *self.peek() else {
            let statement = self.simple()?;
            self.end_statement()?;
            return Ok(statement);
        };
        match word {
            "if" => {
                self.at += 1;
                let condition = self.condition()?;
                let then = self.body()?;
                let before = self.at;
                self.skip_ends();
                if self.takes_word("else") {
                    let otherwise = Box::new(self.body()?);
                    return Ok(Statement::If(condition, Box::new(then), Some(otherwise)));
                }
                self.at = before;
                Ok(Statement::If(condition, Box::new(then), None))
            }
            "while" => {
                self.at += 1;
                let condition = self.condition()?;
                Ok(Statement::While(condition, Box::new(self.body()?)))
            }
            "do" => {
                self.at += 1;
                let body = self.body()?;
                self.skip_ends();
                if !self.takes_word("while") {
                    return self.unexpected();
                }
                let condition = self.condition()?;
                self.end_statement()?;
                Ok(Statement::Do(Box::new(body), condition))
            }
            "for" => {
                self.at += 1;
                self.for_loop()
            }
            "switch" => {
                self.at += 1;
                self.switch()
            }
            _ => {
                let statement = self.simple()?;
                self.end_statement()?;
                Ok(statement)
            }
        }
    }

    fn for_loop(&mut self) -> Result<Statement> {
        self.expect("(")?;
        if let [Token::Name(key), Token::Word("in"), ..] = &self.tokens[self.at..] {
            let start = self.at;
            let key = Rc::clone(key);
            self.at += 2;
            let array = self.array()?;
            if self.takes(")") {
                let key = self.place(&key);
                return Ok(Statement::ForIn(key, array, Box::new(self.body()?)));
            }
            self.at = start;
        }
        let mut parts = [None, None];
        let mut condition = None;
        for (index, end) in [";", ";", ")"].into_iter().enumerate() {
            self.skip_lines();
            if !self.is_sign(end) {
                match index {
                    0 => parts[0] = Some(Box::new(self.simple()?)),
                    1 => condition = Some(self.expression()?),
                    _ => parts[1] = Some(Box::new(self.simple()?)),
                }
            }
            self.skip_lines();
            self.expect(end)?;
        }
        let [start, step] = parts;
        Ok(Statement::For(
            start,
            condition,
            step,
            Box::new(self.body()?),
        ))
    }

    fn switch(&mut self) -> Result<Statement> {
        let value = self.condition()?;
        self.skip_lines();
        self.expect("{")?;
        let mut cases = Vec::new();
        loop {
            self.skip_ends();
            if self.takes("}") {
                return Ok(Statement::Switch(value, cases));
            }
            let case = if self.takes_word("default") {
                None
            } else if self.takes_word("case") {
                Some(self.unary()?)
            } else {
                return self.unexpected();
            };
            self.expect(":")?;
            let mut statements = Vec::new();
            loop {
                self.skip_ends();
                if self.is_sign("}") || self.is_word("case") || self.is_word("default") {
                    break;
                }
                statements.push(self.statement()?);
            }
            cases.push((case, statements));
        }
    }

    fn is_at_end(&self) -> bool {
        matches!(
            self.peek(),
            Token::Line | Token::End | Token::Sign(";" | "}" | ">" | ">>" | "|")
        )
    }

    /// A statement without others inside, and without its end.
    fn simple(&mut self) -> Result<Statement> {
        let Token::Word(word) = *self.peek() else {
            return Ok(Statement::Expression(self.expression()?));
        };
        self.at += 1;
        Ok(match word {
            "print" | "printf" => {
                let values = self.printed()?;
                let mut redirect = None;
                if self.is_sign(">") || self.is_sign(">>") || self.is_sign("|") {
                    let sign = self.next();
                    let target = self.joined(true)?;
                    redirect = Some(match sign {
                        Token::Sign(">") => Redirect::File(target),
                        Token::Sign(">>") => Redirect::Append(target),
                        _ => Redirect::Pipe(target),
                    });
                }
                match word {
                    "print" => Statement::Print(values, redirect),
                    _ if values.is_empty() => return self.unexpected(),
                    _ => Statement::Printf(values, redirect),
                }
            }
            "next" => Statement::Next,
            "nextfile" => Statement::NextFile,
            "break" => Statement::Break,
            "continue" => Statement::Continue,
            "exit" | "return" => {
                let value = match self.is_at_end() {
                    true => None,
                    false => Some(self.expression()?),
                };
                match word {
                    "exit" => Statement::Exit(value),
                    _ => Statement::Return(value),
                }
            }
            "delete" => {
                let has_group = self.takes("(");
                let mut array = self.array()?;
                let index = array.path.pop();
                if has_group {
                    self.expect(")")?;
                }
                Statement::Delete(array, index)
            }
            _ => {
                self.at -= 1;
                Statement::Expression(self.expression()?)
            }
        })
    }

    /// What follows `print`: values with or without a `(` around all of them.
    fn printed(&mut self) -> Result<Vec<Expression>> {
        if self.is_at_end() {
            return Ok(Vec::new());
        }
        let start = self.at;
        if self.takes("(") {
            let before = std::mem::replace(&mut self.no_greater, false);
            let values = self.list(")");
            self.no_greater = before;
            if values.is_ok() && self.is_at_end() {
                return values;
            }
            self.at = start;
        }
        let before = std::mem::replace(&mut self.no_greater, true);
        let mut values = Vec::new();
        let result = loop {
            match self.expression() {
                Ok(value) => values.push(value),
                Err(err) => break Err(err),
            }
            if !self.takes(",") {
                break Ok(());
            }
            self.skip_lines();
        };
        self.no_greater = before;
        result.map(|()| values)
    }

    /// Expressions with a `,` between them, up to a sign, which is skipped.
    fn list(&mut self, end: &str) -> Result<Vec<Expression>> {
        let mut values = Vec::new();
        self.skip_lines();
        while !self.takes(end) {
            values.push(self.expression()?);
            self.skip_lines();
            if !self.is_sign(end) {
                self.expect(",")?;
                self.skip_lines();
            }
        }
        Ok(values)
    }

    fn index(&mut self) -> Result<Vec<Expression>> {
        let before = std::mem::replace(&mut self.no_greater, false);
        let index = self.list("]");
        self.no_greater = before;
        match index {
            Ok(index) if index.is_empty() => self.unexpected(),
            index => index,
        }
    }

    fn expression(&mut self) -> Result<Expression> {
        self.depth += 1;
        if self.depth > 500 {
            return Err(String::from("the program is nested too deep"));
        }
        let expression = self.ternary();
        self.depth -= 1;
        expression
    }

    fn ternary(&mut self) -> Result<Expression> {
        let condition = self.or()?;
        if self.takes("?") {
            self.skip_lines();
            let yes = self.expression()?;
            self.skip_lines();
            self.expect(":")?;
            self.skip_lines();
            let no = self.expression()?;
            return Ok(Expression::Condition(
                Box::new(condition),
                Box::new(yes),
                Box::new(no),
            ));
        }
        self.assignment(condition)
    }

    /// Changes what was read into an assignment, if a sign for it follows.
    fn assignment(&mut self, left: Expression) -> Result<Expression> {
        let operator = match self.peek() {
            Token::Sign("=") => None,
            Token::Sign("+=") => Some(Operator::Add),
            Token::Sign("-=") => Some(Operator::Subtract),
            Token::Sign("*=") => Some(Operator::Multiply),
            Token::Sign("/=") => Some(Operator::Divide),
            Token::Sign("%=") => Some(Operator::Modulo),
            Token::Sign("^=" | "**=") => Some(Operator::Power),
            _ => return Ok(left),
        };
        // In `a && b = 1`, only the last part is a target.
        let (rebuild, target): (Option<Box<dyn FnOnce(Expression) -> Expression>>, _) = match left {
            Expression::Get(target) => (None, target),
            Expression::And(first, last) => match *last {
                Expression::Get(target) => (
                    Some(Box::new(|last| Expression::And(first, Box::new(last)))),
                    target,
                ),
                _ => return self.unexpected(),
            },
            Expression::Or(first, last) => match *last {
                Expression::Get(target) => (
                    Some(Box::new(|last| Expression::Or(first, Box::new(last)))),
                    target,
                ),
                _ => return self.unexpected(),
            },
            Expression::Not(inside) => match *inside {
                Expression::Get(target) => (
                    Some(Box::new(|inside| Expression::Not(Box::new(inside)))),
                    target,
                ),
                _ => return self.unexpected(),
            },
            _ => return self.unexpected(),
        };
        self.at += 1;
        self.skip_lines();
        let value = Box::new(self.expression()?);
        let target = Box::new(target);
        let assignment = match operator {
            Some(operator) => Expression::Change(target, operator, value),
            None => match (*target, *value) {
                (Target::Variable(place), Expression::Join(mut parts))
                    if is_own(place)
                        && matches!(&parts[0], Expression::Get(Target::Variable(first)) if *first == place)
                        && parts.iter().all(is_plain) =>
                {
                    parts.remove(0);
                    Expression::Extend(place, parts)
                }
                (target, value) => Expression::Set(Box::new(target), Box::new(value)),
            },
        };
        Ok(match rebuild {
            Some(rebuild) => rebuild(assignment),
            None => assignment,
        })
    }

    fn or(&mut self) -> Result<Expression> {
        let mut left = self.and()?;
        while self.takes("||") {
            self.skip_lines();
            left = Expression::Or(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Expression> {
        let mut left = self.contained()?;
        while self.takes("&&") {
            self.skip_lines();
            left = Expression::And(Box::new(left), Box::new(self.contained()?));
        }
        Ok(left)
    }

    /// The name of an array, or of one inside another.
    fn array(&mut self) -> Result<ArrayName> {
        let Token::Name(name) = self.next() else {
            self.at -= 1;
            return self.unexpected();
        };
        let place = self.place(&name);
        Ok(ArrayName {
            place,
            path: self.path()?,
        })
    }

    fn path(&mut self) -> Result<Vec<Vec<Expression>>> {
        let mut path = Vec::new();
        while self.takes("[") {
            path.push(self.index()?);
        }
        Ok(path)
    }

    fn contained(&mut self) -> Result<Expression> {
        let mut left = self.matched()?;
        while self.takes_word("in") {
            left = Expression::In(vec![left], self.array()?);
        }
        Ok(left)
    }

    fn matched(&mut self) -> Result<Expression> {
        let mut left = self.compared()?;
        loop {
            let is_negated = match self.peek() {
                Token::Sign("~") => false,
                Token::Sign("!~") => true,
                _ => return Ok(left),
            };
            self.at += 1;
            let pattern = Box::new(self.compared()?);
            left = Expression::Match(is_negated, Box::new(left), pattern);
        }
    }

    fn compared(&mut self) -> Result<Expression> {
        let mut left = self.joined(false)?;
        loop {
            let comparison = match self.peek() {
                Token::Sign("<") => Comparison::Less,
                Token::Sign("<=") => Comparison::LessOrEqual,
                Token::Sign("==") => Comparison::Equal,
                Token::Sign("!=") => Comparison::NotEqual,
                Token::Sign(">") if !self.no_greater => Comparison::Greater,
                Token::Sign(">=") => Comparison::GreaterOrEqual,
                _ => return Ok(left),
            };
            self.at += 1;
            let right = Box::new(self.joined(false)?);
            left = Expression::Compare(comparison, Box::new(left), right);
        }
    }

    /// Whether the next word can begin another part of a joined text.
    fn begins_value(&self) -> bool {
        match self.peek() {
            Token::Number(_) | Token::Text(_) | Token::Regex(_) => true,
            Token::Name(_) | Token::Call(_) | Token::Builtin(_) => true,
            Token::Sign(sign) => matches!(*sign, "$" | "(" | "-" | "+" | "++" | "--"),
            _ => false,
        }
    }

    /// Values one after the other, and `command | getline`.
    fn joined(&mut self, is_target: bool) -> Result<Expression> {
        let mut parts = vec![self.sum()?];
        loop {
            while self.begins_value() {
                parts.push(self.sum()?);
            }
            let is_command = matches!(
                self.tokens[self.at..],
                [Token::Sign("|" | "|&"), Token::Word("getline"), ..]
            );
            if !is_command || is_target {
                break;
            }
            self.at += 2;
            let command = Box::new(join(parts));
            let target = self.optional_target()?;
            parts = vec![Expression::GetLine(target, Source::Command(command))];
        }
        Ok(join(parts))
    }

    fn sum(&mut self) -> Result<Expression> {
        let mut left = self.product()?;
        loop {
            let operator = match self.peek() {
                Token::Sign("+") => Operator::Add,
                Token::Sign("-") => Operator::Subtract,
                _ => return Ok(left),
            };
            self.at += 1;
            left = Expression::Calculate(operator, Box::new(left), Box::new(self.product()?));
        }
    }

    fn product(&mut self) -> Result<Expression> {
        let mut left = self.unary()?;
        loop {
            let operator = match self.peek() {
                Token::Sign("*") => Operator::Multiply,
                Token::Sign("/") => Operator::Divide,
                Token::Sign("%") => Operator::Modulo,
                _ => return Ok(left),
            };
            self.at += 1;
            left = Expression::Calculate(operator, Box::new(left), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Expression> {
        for (sign, build) in [
            ("!", Expression::Not as fn(Box<Expression>) -> Expression),
            ("-", Expression::Negate),
            ("+", Expression::ToNumber),
        ] {
            if self.takes(sign) {
                self.depth += 1;
                if self.depth > 500 {
                    return Err(String::from("the program is nested too deep"));
                }
                let inside = self.unary()?;
                self.depth -= 1;
                // `! x ~ y` means `! (x ~ y)`, as in other versions.
                if sign == "!" && (self.is_sign("~") || self.is_sign("!~")) {
                    let is_negated = self.is_sign("!~");
                    self.at += 1;
                    let pattern = Box::new(self.compared()?);
                    let found = Expression::Match(is_negated, Box::new(inside), pattern);
                    return Ok(Expression::Not(Box::new(found)));
                }
                return Ok(build(Box::new(inside)));
            }
        }
        self.power()
    }

    fn power(&mut self) -> Result<Expression> {
        let base = self.postfix()?;
        if self.takes("^") || self.takes("**") {
            // It binds stronger than a sign before it, but not than one behind it.
            let exponent = match self.is_sign("-") || self.is_sign("+") || self.is_sign("!") {
                true => self.unary()?,
                false => self.power()?,
            };
            return Ok(Expression::Calculate(
                Operator::Power,
                Box::new(base),
                Box::new(exponent),
            ));
        }
        Ok(base)
    }

    fn postfix(&mut self) -> Result<Expression> {
        let value = self.primary()?;
        if let Expression::Get(target) = value {
            for (sign, step) in [("++", 1.0), ("--", -1.0)] {
                if self.takes(sign) {
                    return Ok(Expression::Step(Box::new(target), step, false));
                }
            }
            return Ok(Expression::Get(target));
        }
        Ok(value)
    }

    fn target(&mut self) -> Result<Target> {
        match self.primary()? {
            Expression::Get(target) => Ok(target),
            _ => self.unexpected(),
        }
    }

    fn optional_target(&mut self) -> Result<Option<Box<Target>>> {
        let is_target = self.is_sign("$") || matches!(self.peek(), Token::Name(_));
        Ok(match is_target {
            true => Some(Box::new(self.target()?)),
            false => None,
        })
    }

    fn primary(&mut self) -> Result<Expression> {
        match self.next() {
            Token::Number(value) => Ok(Expression::Number(value)),
            Token::Text(text) => Ok(Expression::Text(text)),
            Token::Regex(pattern) => {
                let regex = regex(&pattern, false)?;
                Ok(Expression::Regex(regex, pattern.into()))
            }
            Token::Name(name) => {
                let place = self.place(&name);
                let mut path = self.path()?;
                Ok(Expression::Get(match path.pop() {
                    Some(index) => Target::Element(ArrayName { place, path }, index),
                    None => Target::Variable(place),
                }))
            }
            Token::Call(name) => {
                let function = self.function(&name);
                self.expect("(")?;
                Ok(Expression::Call(function, self.arguments()?))
            }
            Token::Builtin(name) => {
                let arguments = match self.takes("(") {
                    true => self.arguments()?,
                    false if name == "length" => Vec::new(),
                    false => return self.unexpected(),
                };
                self.check(name, &arguments)?;
                Ok(Expression::Builtin(name, arguments))
            }
            Token::Word("getline") => {
                let target = self.optional_target()?;
                let source = match self.takes("<") {
                    // The name of the file is a single value.
                    true => Source::File(Box::new(self.postfix()?)),
                    false => Source::Input,
                };
                Ok(Expression::GetLine(target, source))
            }
            Token::Sign("$") => {
                for (sign, step) in [("++", 1.0), ("--", -1.0)] {
                    if self.takes(sign) {
                        let target = Box::new(self.target()?);
                        let field = Box::new(Expression::Step(target, step, true));
                        return Ok(Expression::Get(Target::Field(field)));
                    }
                }
                let field = match self.is_sign("-") || self.is_sign("+") || self.is_sign("!") {
                    true => self.unary()?,
                    false => self.primary()?,
                };
                Ok(Expression::Get(Target::Field(Box::new(field))))
            }
            Token::Sign(sign @ ("++" | "--")) => {
                let step = if sign == "++" { 1.0 } else { -1.0 };
                Ok(Expression::Step(Box::new(self.target()?), step, true))
            }
            Token::Sign("(") => {
                let before = std::mem::replace(&mut self.no_greater, false);
                let values = self.list(")");
                self.no_greater = before;
                let mut values = values?;
                match values.len() {
                    0 => self.unexpected(),
                    1 => Ok(Expression::Group(Box::new(values.remove(0)))),
                    _ if self.takes_word("in") => Ok(Expression::In(values, self.array()?)),
                    _ => self.unexpected(),
                }
            }
            _ => {
                self.at -= 1;
                self.unexpected()
            }
        }
    }

    fn arguments(&mut self) -> Result<Vec<Expression>> {
        let before = std::mem::replace(&mut self.no_greater, false);
        let arguments = self.list(")");
        self.no_greater = before;
        arguments
    }

    /// Makes sure that a function of awk itself gets what it needs.
    fn check(&self, name: &str, arguments: &[Expression]) -> Result<()> {
        let (least, most) = match name {
            "systime" | "rand" => (0, 0),
            "length" | "srand" | "fflush" => (0, 1),
            "strftime" => (0, 3),
            "cos" | "exp" | "int" | "log" | "sin" | "sqrt" | "compl" | "strtonum" | "system"
            | "tolower" | "toupper" => (1, 1),
            "close" => (1, 2),
            "mktime" => (1, 2),
            "asort" | "asorti" => (1, 3),
            "isarray" | "typeof" => (1, 1),
            "atan2" | "index" | "lshift" | "rshift" => (2, 2),
            "match" | "substr" | "sub" | "gsub" => (2, 3),
            "split" | "patsplit" => (2, 4),
            "gensub" => (3, 4),
            "and" | "or" | "xor" => (2, usize::MAX),
            _ => (1, usize::MAX),
        };
        if arguments.len() < least || arguments.len() > most {
            return Err(format!(
                "{} is invalid as number of arguments for {name}",
                arguments.len()
            ));
        }
        let is_array = |index: usize| {
            matches!(
                arguments.get(index),
                None | Some(Expression::Get(Target::Variable(_) | Target::Element(..)))
            )
        };
        let is_right = match name {
            "split" | "patsplit" => is_array(1) && is_array(3),
            "asort" | "asorti" => is_array(0) && is_array(1),
            "match" => is_array(2),
            "sub" | "gsub" => matches!(arguments.get(2), None | Some(Expression::Get(_))),
            _ => true,
        };
        match is_right {
            true => Ok(()),
            false => Err(format!("{name}: an argument is not a variable")),
        }
    }
}

/// Whether awk itself does nothing with a variable.
fn is_own(place: Place) -> bool {
    matches!(place, Place::Local(_))
        || matches!(place, Place::Global(place) if place >= NAMES.len())
}

/// Whether an expression changes no variables.
fn is_plain(expression: &Expression) -> bool {
    match expression {
        Expression::Number(_) | Expression::Text(_) => true,
        Expression::Get(Target::Variable(_)) => true,
        Expression::Get(Target::Field(number)) => is_plain(number),
        Expression::Get(Target::Element(array, index)) => {
            array.path.iter().flatten().chain(index).all(is_plain)
        }
        Expression::Group(inside) | Expression::Negate(inside) | Expression::ToNumber(inside) => {
            is_plain(inside)
        }
        Expression::Calculate(_, left, right) => is_plain(left) && is_plain(right),
        Expression::Condition(condition, yes, no) => {
            is_plain(condition) && is_plain(yes) && is_plain(no)
        }
        Expression::Compare(_, left, right) => is_plain(left) && is_plain(right),
        Expression::Join(parts) => parts.iter().all(is_plain),
        Expression::Builtin(
            "substr" | "sprintf" | "length" | "index" | "toupper" | "tolower" | "int",
            arguments,
        ) => arguments.iter().all(is_plain),
        _ => false,
    }
}

fn join(mut parts: Vec<Expression>) -> Expression {
    match parts.len() {
        1 => parts.remove(0),
        _ => Expression::Join(parts),
    }
}
