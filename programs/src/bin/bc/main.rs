//! Calculates with numbers of any length.

mod dc;
mod number;
mod parse;

use std::{
    collections::{BTreeMap, HashMap},
    env, fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    process::ExitCode,
};

use ristux_programs::{
    args::{self, Known},
    describe, end_with_reader, path,
};

use crate::{
    number::{Num, functions},
    parse::{Argument, Expression, Function, Parser, Place, Printed, Statement},
};

const HELP: &str = "\
Usage: bc [OPTION]... [FILE]...
Calculate with numbers of any length. The files are read first, then the
standard input.

  -l, --mathlib   scale=20, and the functions s c a l e j
  -q, --quiet     accepted; there is no greeting
  -i, --interactive, -s, --standard, -w, --warn  accepted

  scale=NUM       digits after the point; ibase and obase are the number systems
  sqrt(X) length(X) scale(X) read()
  if while for break continue define auto return print halt quit
";

const KNOWN: Known = Known {
    short: "hilqswv",
    long: &[
        ("help", 'h'),
        ("interactive", 'i'),
        ("mathlib", 'l'),
        ("quiet", 'q'),
        ("standard", 's'),
        ("warn", 'w'),
        ("version", 'v'),
    ],
    stops_early: false,
};

/// Why the statements end before the last one.
enum Stop {
    Break,
    Continue,
    Return(Num),
    Halt,
    Error(String),
}

type Result<T> = std::result::Result<T, Stop>;

type Array = BTreeMap<usize, Num>;

struct Machine {
    variables: HashMap<String, Num>,
    arrays: HashMap<String, Array>,
    functions: HashMap<String, Function>,
    scale: usize,
    input_base: u32,
    output_base: Num,
    last: Num,
    has_library: bool,
    /// How long lines can be, or zero.
    width: usize,
    depth: usize,
    /// The names of the functions that run.
    names: Vec<String>,
}

/// How many digits a line can have, or zero for all.
fn line_width() -> usize {
    env::var("BC_LINE_LENGTH")
        .or_else(|_| env::var("DC_LINE_LENGTH"))
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
        .map_or(69, |width| width.saturating_sub(1))
}

fn main() -> ExitCode {
    end_with_reader();
    let called = env::args_os().next().unwrap_or_default();
    if called.to_string_lossy().rsplit('/').next() == Some("dc") {
        return dc::main();
    }
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprint!("bc: {message}\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    let has = |wanted: char| found.options.iter().any(|(letter, _)| *letter == wanted);
    if has('h') {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if has('v') {
        println!("bc (ristux) {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let mut machine = Machine {
        variables: HashMap::new(),
        arrays: HashMap::new(),
        functions: HashMap::new(),
        scale: if has('l') { 20 } else { 0 },
        input_base: 10,
        output_base: Num::from(10),
        last: Num::default(),
        has_library: has('l'),
        width: line_width(),
        depth: 0,
        names: Vec::new(),
    };
    for name in &found.rest {
        match fs::read(path(name)) {
            Ok(text) => {
                if !machine.run(&String::from_utf8_lossy(&text)) {
                    return ExitCode::SUCCESS;
                }
            }
            Err(err) => {
                eprintln!(
                    "File {} is unavailable: {}",
                    String::from_utf8_lossy(name),
                    describe(&err)
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let input = io::stdin();
    if !input.is_terminal() {
        let mut text = Vec::new();
        let _ = input.lock().read_to_end(&mut text);
        machine.run(&String::from_utf8_lossy(&text));
        return ExitCode::SUCCESS;
    }
    // At a terminal, each line is answered as soon as it is complete.
    let mut text = String::new();
    while input.lock().read_line(&mut text).is_ok_and(|len| len > 0) {
        let count = |sign: char| text.matches(sign).count();
        if count('{') > count('}') || text.ends_with("\\\n") {
            continue;
        }
        if !machine.run(&std::mem::take(&mut text)) {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn unescape(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        if char != '\\' {
            result.push(char);
            continue;
        }
        match chars.next() {
            Some('n') => result.push('\n'),
            Some('t') => result.push('\t'),
            Some('r') => result.push('\r'),
            Some('a') => result.push('\x07'),
            Some('b') => result.push('\x08'),
            Some('f') => result.push('\x0c'),
            Some('q') => result.push('"'),
            Some('e' | '\\') | None => result.push('\\'),
            Some(_) => {}
        }
    }
    result
}

fn error<T>(message: impl Into<String>) -> Result<T> {
    Err(Stop::Error(message.into()))
}

impl Machine {
    /// Runs a text. Gives `false` when nothing should run after it.
    fn run(&mut self, text: &str) -> bool {
        let mut parser = Parser::new(text);
        while !parser.is_done() {
            let statements = match parser.line() {
                Ok(statements) => statements,
                Err(wrong) => {
                    eprintln!("{}", wrong.0);
                    parser.recover();
                    continue;
                }
            };
            for statement in &statements {
                match self.execute(statement) {
                    Ok(()) => {}
                    Err(Stop::Halt) => {
                        let _ = io::stdout().flush();
                        return false;
                    }
                    Err(Stop::Error(message)) => {
                        let _ = io::stdout().flush();
                        let name = self.names.last().map_or("(main)", String::as_str);
                        eprintln!("Runtime error (func={name}): {message}");
                        self.names.clear();
                        self.depth = 0;
                        break;
                    }
                    Err(_) => break,
                }
            }
            let _ = io::stdout().flush();
        }
        !parser.has_quit
    }

    fn show(&self, value: &Num) -> String {
        let text = value.show(&self.output_base);
        if self.width == 0 || text.len() <= self.width {
            return text;
        }
        let lines: Vec<String> = text
            .as_bytes()
            .chunks(self.width - 1 + usize::from(self.width == 1))
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        lines.join("\\\n")
    }

    fn all(&mut self, statements: &[Statement]) -> Result<()> {
        statements
            .iter()
            .try_for_each(|statement| self.execute(statement))
    }

    fn is_true(&mut self, condition: &Expression) -> Result<bool> {
        self.value(condition).map(|value| !value.is_zero())
    }

    /// Runs the body of a loop. Gives `false` after `break`.
    fn turn(&mut self, body: &Statement) -> Result<bool> {
        match self.execute(body) {
            Ok(()) | Err(Stop::Continue) => Ok(true),
            Err(Stop::Break) => Ok(false),
            Err(stop) => Err(stop),
        }
    }

    fn execute(&mut self, statement: &Statement) -> Result<()> {
        match statement {
            Statement::Expression(expression) => {
                let value = self.value(expression)?;
                if !matches!(expression, Expression::Set(..)) {
                    println!("{}", self.show(&value));
                    self.last = value;
                }
            }
            Statement::Text(text) => print!("{text}"),
            Statement::Print(parts) => {
                for part in parts {
                    match part {
                        Printed::Text(text) => print!("{}", unescape(text)),
                        Printed::Value(expression) => {
                            let value = self.value(expression)?;
                            print!("{}", self.show(&value));
                            self.last = value;
                        }
                    }
                }
            }
            Statement::If(condition, then, other) => {
                if self.is_true(condition)? {
                    self.execute(then)?;
                } else if let Some(other) = other {
                    self.execute(other)?;
                }
            }
            Statement::While(condition, body) => {
                while self.is_true(condition)? && self.turn(body)? {}
            }
            Statement::For(first, condition, step, body) => {
                if let Some(first) = first {
                    self.value(first)?;
                }
                while condition
                    .as_ref()
                    .map_or(Ok(true), |condition| self.is_true(condition))?
                    && self.turn(body)?
                {
                    if let Some(step) = step {
                        self.value(step)?;
                    }
                }
            }
            Statement::Block(statements) => self.all(statements)?,
            Statement::Break => return Err(Stop::Break),
            Statement::Continue => return Err(Stop::Continue),
            Statement::Return(value) => {
                let value = value.as_ref().map(|value| self.value(value)).transpose()?;
                return Err(Stop::Return(value.unwrap_or_default()));
            }
            Statement::Halt => return Err(Stop::Halt),
            Statement::Define(name, function) => {
                self.functions.insert(name.clone(), function.clone());
            }
        }
        Ok(())
    }

    fn index(&mut self, expression: &Expression) -> Result<usize> {
        let value = self.value(expression)?;
        match value.to_int().and_then(|index| usize::try_from(index).ok()) {
            Some(index) if index < 16_777_216 => Ok(index),
            _ => error("Array subscript out of bounds."),
        }
    }

    fn get(&mut self, place: &Place) -> Result<Num> {
        Ok(match place {
            Place::Variable(name) => self.variables.get(name).cloned().unwrap_or_default(),
            Place::Element(name, index) => {
                let index = self.index(index)?;
                self.arrays
                    .get(name)
                    .and_then(|array| array.get(&index))
                    .cloned()
                    .unwrap_or_default()
            }
            Place::Scale => Num::from(self.scale as u64),
            Place::InputBase => Num::from(u64::from(self.input_base)),
            Place::OutputBase => self.output_base.clone(),
            Place::Last => self.last.clone(),
        })
    }

    fn set(&mut self, place: &Place, value: Num) -> Result<()> {
        match place {
            Place::Variable(name) => {
                self.variables.insert(name.clone(), value);
            }
            Place::Element(name, index) => {
                let index = self.index(index)?;
                self.arrays
                    .entry(name.clone())
                    .or_default()
                    .insert(index, value);
            }
            Place::Scale => match value.to_int().and_then(|scale| usize::try_from(scale).ok()) {
                Some(scale) if scale < 1 << 31 => self.scale = scale,
                _ => eprintln!("Runtime warning (func=(main)): negative scale, set to 0"),
            },
            Place::InputBase => match value.to_int() {
                Some(base @ 2..=36) => self.input_base = base as u32,
                Some(base) if base < 2 => {
                    self.input_base = 2;
                    eprintln!("Runtime warning (func=(main)): ibase too small, set to 2");
                }
                _ => {
                    self.input_base = 36;
                    eprintln!("Runtime warning (func=(main)): ibase too large, set to 36");
                }
            },
            Place::OutputBase => match value.to_int() {
                Some(base) if (2..=999_999_999).contains(&base) => {
                    self.output_base = Num::from(base as u64)
                }
                _ => {
                    self.output_base = Num::from(2);
                    eprintln!("Runtime warning (func=(main)): obase too small, set to 2");
                }
            },
            Place::Last => self.last = value,
        }
        Ok(())
    }

    fn calculate(&self, sign: &str, left: &Num, right: &Num) -> Result<Num> {
        let truth = |value: bool| Num::from(u64::from(value));
        Ok(match sign {
            "+" => left.plus(right),
            "-" => left.minus(right),
            "*" => left.times(right, self.scale),
            "/" if right.is_zero() => return error("Divide by zero"),
            "%" if right.is_zero() => return error("Modulo by zero"),
            "/" => left.divided(right, self.scale),
            "%" => left.rest(right, self.scale),
            "^" => {
                if right.scale > 0 && !right.minus(&right.with_scale(0)).is_zero() {
                    eprintln!("Runtime warning (func=(main)): non-zero scale in exponent");
                }
                let Some(exponent) = right
                    .to_int()
                    .filter(|exponent| exponent.unsigned_abs() < 1 << 31)
                else {
                    return error("exponent too large in raise");
                };
                if left.is_zero() && exponent < 0 {
                    return error("Divide by zero");
                }
                left.power(exponent, self.scale)
            }
            "==" => truth(left == right || left.cmp(right).is_eq()),
            "!=" => truth(left.cmp(right).is_ne()),
            "<" => truth(left < right),
            ">" => truth(left > right),
            "<=" => truth(left <= right),
            ">=" => truth(left >= right),
            _ => left.clone(),
        })
    }

    fn value(&mut self, expression: &Expression) -> Result<Num> {
        match expression {
            Expression::Number(text) => Ok(Num::parse(text, self.input_base)),
            Expression::Get(place) => self.get(place),
            Expression::Set(place, sign, value) => {
                let mut value = self.value(value)?;
                if !sign.is_empty() {
                    let old = self.get(place)?;
                    value = self.calculate(sign, &old, &value)?;
                }
                self.set(place, value.clone())?;
                Ok(value)
            }
            Expression::Step(place, is_up, wants_old) => {
                let old = self.get(place)?;
                let one = Num::from(1);
                let new = if *is_up {
                    old.plus(&one)
                } else {
                    old.minus(&one)
                };
                self.set(place, new.clone())?;
                Ok(if *wants_old { old } else { new })
            }
            Expression::Negate(value) => Ok(self.value(value)?.negated()),
            Expression::Not(value) => Ok(Num::from(u64::from(self.value(value)?.is_zero()))),
            Expression::Two(sign @ ("&&" | "||"), left, right) => {
                // Both sides are calculated, as always in this language.
                let (left, right) = (self.is_true(left)?, self.is_true(right)?);
                Ok(Num::from(u64::from(if *sign == "&&" {
                    left && right
                } else {
                    left || right
                })))
            }
            Expression::Two(sign, left, right) => {
                let (left, right) = (self.value(left)?, self.value(right)?);
                self.calculate(sign, &left, &right)
            }
            Expression::Call(name, arguments) => self.call(name, arguments),
        }
    }

    fn call(&mut self, name: &str, arguments: &[Argument]) -> Result<Num> {
        if let Some(function) = self.functions.get(name).cloned() {
            return self.run_function(name, &function, arguments);
        }
        let mut values = Vec::new();
        for argument in arguments {
            match argument {
                Argument::Value(value) => values.push(self.value(value)?),
                Argument::Array(array) if name == "length" => {
                    let len = self
                        .arrays
                        .get(array)
                        .and_then(|array| array.last_key_value())
                        .map_or(0, |(last, _)| last + 1);
                    return Ok(Num::from(len as u64));
                }
                Argument::Array(_) => return error("Parameter type mismatch"),
            }
        }
        let scale = self.scale;
        Ok(match (name, values.as_slice()) {
            ("sqrt", [value]) if value.is_negative() => {
                return error("Square root of a negative number");
            }
            ("sqrt", [value]) => value.root(scale),
            ("length", [value]) => Num::from(value.len() as u64),
            ("scale", [value]) => Num::from(value.scale as u64),
            ("read", []) => {
                let mut line = String::new();
                let _ = io::stdin().read_line(&mut line);
                let text = line.trim();
                match text.strip_prefix('-') {
                    Some(text) => Num::parse(text, self.input_base).negated(),
                    None => Num::parse(text, self.input_base),
                }
            }
            ("s", [value]) if self.has_library => functions::s(value, scale),
            ("c", [value]) if self.has_library => functions::c(value, scale),
            ("a", [value]) if self.has_library => functions::a(value, scale),
            ("l", [value]) if self.has_library => functions::l(value, scale),
            ("e", [value]) if self.has_library => functions::e(value, scale),
            ("j", [order, value]) if self.has_library => functions::j(order, value, scale),
            _ => return error(format!("Function {name} not defined.")),
        })
    }

    fn run_function(
        &mut self,
        name: &str,
        function: &Function,
        arguments: &[Argument],
    ) -> Result<Num> {
        const DEEPEST: usize = 2000;
        if function.parameters.len() != arguments.len() {
            return error("Parameter number mismatch");
        }
        if self.depth >= DEEPEST {
            return error("Function calls are nested too deeply");
        }
        let mut values = Vec::new();
        for ((_, is_array), argument) in function.parameters.iter().zip(arguments) {
            values.push(match (argument, is_array) {
                (Argument::Value(value), false) => (Some(self.value(value)?), None),
                (Argument::Array(array), true) => (
                    None,
                    Some(self.arrays.get(array).cloned().unwrap_or_default()),
                ),
                _ => return error("Parameter type mismatch"),
            });
        }
        values.resize_with(function.parameters.len() + function.locals.len(), || {
            (None, None)
        });
        // What had these names before comes back afterwards.
        let names = function.parameters.iter().chain(&function.locals);
        let mut old = Vec::new();
        for ((name, is_array), (value, array)) in names.zip(values) {
            old.push(match is_array {
                true => (
                    name,
                    true,
                    None,
                    self.arrays.insert(name.clone(), array.unwrap_or_default()),
                ),
                false => (
                    name,
                    false,
                    self.variables
                        .insert(name.clone(), value.unwrap_or_default()),
                    None,
                ),
            });
        }
        self.depth += 1;
        self.names.push(name.to_owned());
        let result = self.all(&function.body);
        self.depth = self.depth.saturating_sub(1);
        if !matches!(result, Err(Stop::Error(_))) {
            self.names.pop();
        }
        for (name, is_array, value, array) in old.into_iter().rev() {
            match (is_array, value, array) {
                (true, _, Some(array)) => drop(self.arrays.insert(name.clone(), array)),
                (true, ..) => drop(self.arrays.remove(name)),
                (_, Some(value), _) => drop(self.variables.insert(name.clone(), value)),
                _ => drop(self.variables.remove(name)),
            }
        }
        match result {
            Ok(()) => Ok(Num::default()),
            Err(Stop::Return(value)) => Ok(value),
            Err(Stop::Break | Stop::Continue) => Ok(Num::default()),
            Err(stop) => Err(stop),
        }
    }
}
