//! `dc`, a calculator with a stack, which uses the numbers of `bc`.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, Write},
    process::{Command, ExitCode},
    rc::Rc,
};

use ristux_programs::{
    args::{self, Known},
    describe, path,
};

use crate::number::Num;

const HELP: &str = "\
Usage: dc [OPTION]... [FILE]...
Calculate with numbers of any length, which come before what is done with them: `dc -e '2 3 + p'`
shows 5. Without -e or files, commands come from the standard input.

  -e, --expression=TEXT  run these commands
  -f, --file=FILE        run the commands in a file

  p n P f     show the top, without a new line, as text, or all of the stack
  + - * / % ~ ^ | v     calculate; ~ gives quotient and rest, | is a power modulo, v the root
  c d r R z   clear, duplicate, swap, rotate, count
  sX lX SX LX :X ;X     registers, their stacks, and their arrays
  [text] x >X <X =X !>X !<X !=X     text, and running it, also after a comparison
  i o k I O K           bases of input and output, digits after the point
  Z X a ? q Q #         lengths, letters, input, the end, comments
";

const KNOWN: Known = Known {
    short: "e:f:hVv",
    long: &[
        ("expression=", 'e'),
        ("file=", 'f'),
        ("help", 'h'),
        ("version", 'V'),
    ],
    stops_early: false,
};

#[derive(Clone)]
enum Value {
    Number(Num),
    Text(Rc<[u8]>),
}

/// One level of a register.
#[derive(Default)]
struct Slot {
    value: Option<Value>,
    array: HashMap<usize, Value>,
}

/// A text that runs, up to where it has come, and for how many texts it stands. What is started
/// by the last command of a text takes its place.
struct Run {
    text: Rc<[u8]>,
    at: usize,
    levels: usize,
}

enum Stop {
    /// Only this command failed.
    Message(String),
    Quit,
}

type Result<T> = std::result::Result<T, Stop>;

fn message<T>(text: impl Into<String>) -> Result<T> {
    Err(Stop::Message(text.into()))
}

pub fn main() -> ExitCode {
    let found = match KNOWN.parse(args::all()) {
        Ok(found) => found,
        Err(message) => {
            eprint!("dc: {message}\n{HELP}");
            return ExitCode::FAILURE;
        }
    };
    if found.has('h') {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if found.has('V') || found.has('v') {
        println!("dc (ristux) {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let mut machine = Machine {
        stack: Vec::new(),
        registers: HashMap::new(),
        scale: 0,
        input_base: 10,
        output_base: Num::from(10),
        width: super::line_width(),
    };
    let mut has_run = false;
    let files = found.rest.iter().map(|it| ('f', Some(it.clone())));
    for (letter, value) in found.options.iter().cloned().chain(files) {
        let value = value.unwrap_or_default();
        let text = match letter {
            'e' => value,
            _ if value == b"-" => match io::read_to_string(io::stdin()) {
                Ok(text) => text.into_bytes(),
                Err(_) => continue,
            },
            _ => match fs::read(path(&value)) {
                Ok(text) => text,
                Err(_) => {
                    eprintln!(
                        "dc: Could not open file {}",
                        String::from_utf8_lossy(&value)
                    );
                    return ExitCode::FAILURE;
                }
            },
        };
        has_run = true;
        if !machine.run(&text) {
            return ExitCode::SUCCESS;
        }
    }
    if !has_run {
        // A text can go over several lines.
        let mut text = Vec::new();
        for line in io::stdin().lock().split(b'\n').map_while(io::Result::ok) {
            text.extend(line);
            text.push(b'\n');
            if depth(&text) > 0 {
                continue;
            }
            if !machine.run(&std::mem::take(&mut text)) {
                return ExitCode::SUCCESS;
            }
        }
        machine.run(&text);
    }
    ExitCode::SUCCESS
}

/// How many texts are open at the end.
fn depth(text: &[u8]) -> i64 {
    let mut depth = 0;
    let mut is_comment = false;
    for byte in text {
        match byte {
            b'\n' => is_comment = false,
            b'#' if depth == 0 => is_comment = true,
            b'[' if !is_comment => depth += 1,
            b']' if !is_comment && depth > 0 => depth -= 1,
            _ => {}
        }
    }
    depth
}

struct Machine {
    stack: Vec<Value>,
    registers: HashMap<u8, Vec<Slot>>,
    scale: usize,
    input_base: u32,
    output_base: Num,
    width: usize,
}

impl Machine {
    /// Returns whether to go on.
    fn run(&mut self, text: &[u8]) -> bool {
        let mut runs = vec![Run {
            text: text.into(),
            at: 0,
            levels: 1,
        }];
        while let Some(run) = runs.last_mut() {
            let Some(command) = run.text.get(run.at).copied() else {
                runs.pop();
                continue;
            };
            run.at += 1;
            match self.command(command, &mut runs) {
                Ok(()) => {}
                Err(Stop::Message(text)) => {
                    let _ = io::stdout().flush();
                    eprintln!("dc: {text}");
                }
                Err(Stop::Quit) => return false,
            }
        }
        let _ = io::stdout().flush();
        true
    }

    fn pop(&mut self) -> Result<Value> {
        self.stack
            .pop()
            .ok_or_else(|| Stop::Message("stack empty".into()))
    }

    fn number(&mut self) -> Result<Num> {
        match self.pop()? {
            Value::Number(number) => Ok(number),
            text => {
                self.stack.push(text);
                message("non-numeric value")
            }
        }
    }

    /// The two upper numbers, or none of them.
    fn numbers(&mut self) -> Result<(Num, Num)> {
        match self.stack.as_slice() {
            [.., Value::Number(_), Value::Number(_)] => {
                let second = self.number()?;
                Ok((self.number()?, second))
            }
            [.., _, _] => message("non-numeric value"),
            _ => message("stack empty"),
        }
    }

    fn push(&mut self, number: Num) {
        self.stack.push(Value::Number(number));
    }

    fn show(&self, value: &Value, is_last: bool) {
        let mut out = io::stdout().lock();
        let _ = match value {
            Value::Text(text) => out.write_all(text),
            Value::Number(number) => {
                let text = number.show(&self.output_base);
                let mut rest = text.as_str();
                while self.width > 0 && rest.len() > self.width {
                    let (line, after) = rest.split_at(self.width);
                    let _ = writeln!(out, "{line}\\");
                    rest = after;
                }
                out.write_all(rest.as_bytes())
            }
        };
        if is_last {
            let _ = out.write_all(b"\n");
        }
    }

    /// Reads a number that begins with `first`.
    fn read(&self, first: u8, run: &mut Run) -> Num {
        let is_negative = first == b'_';
        let start = if is_negative { run.at } else { run.at - 1 };
        let mut has_point = false;
        let rest = run.text[start..].iter().take_while(|byte| match byte {
            b'.' => !std::mem::replace(&mut has_point, true),
            byte => matches!(byte, b'0'..=b'9' | b'A'..=b'F'),
        });
        let text = &run.text[start..start + rest.count()];
        run.at = start + text.len();
        let is_plain = self.input_base == 10 && !text.iter().any(u8::is_ascii_uppercase);
        let text = String::from_utf8_lossy(text);
        let number = if is_plain {
            Num::parse(&text, 10)
        } else {
            // Digits can be larger than the base here.
            let base = Num::from(u64::from(self.input_base));
            let digits = text.chars().filter_map(|it| it.to_digit(16));
            let whole = digits.fold(Num::default(), |value, digit| {
                value.times(&base, 0).plus(&Num::from(u64::from(digit)))
            });
            match text.split_once('.').map_or(0, |it| it.1.len()) {
                0 => whole,
                count => whole.divided(&base.power(count as i64, 0), count),
            }
        };
        if is_negative {
            number.negated()
        } else {
            number
        }
    }

    fn register(&mut self, name: u8) -> &mut Slot {
        let slots = self.registers.entry(name).or_default();
        if slots.is_empty() {
            slots.push(Slot::default());
        }
        let last = slots.len() - 1;
        &mut slots[last]
    }

    /// Starts a text.
    fn start(&self, text: Rc<[u8]>, runs: &mut Vec<Run>) {
        let mut levels = 1;
        // The last command of a text needs no way back, so loops can go on forever.
        if let Some(run) = runs.last()
            && run.text[run.at..].iter().all(u8::is_ascii_whitespace)
        {
            levels += run.levels;
            runs.pop();
        }
        runs.push(Run {
            text,
            at: 0,
            levels,
        });
    }

    fn compare(&mut self, sign: u8, is_not: bool, name: u8, runs: &mut Vec<Run>) -> Result<()> {
        let (second, top) = self.numbers()?;
        let result = match sign {
            b'<' => top < second,
            b'>' => top > second,
            _ => top == second,
        };
        if result == is_not {
            return Ok(());
        }
        match self.register(name).value.clone() {
            Some(Value::Text(text)) => self.start(text, runs),
            Some(number) => self.stack.push(number),
            None => return message(format!("register '{}' (0{name:o}) is empty", name as char)),
        }
        Ok(())
    }

    fn quit(&self, mut levels: usize, runs: &mut Vec<Run>) -> Result<()> {
        while levels > 0 {
            let Some(run) = runs.last_mut() else {
                return Err(Stop::Quit);
            };
            if run.levels > levels {
                // This one stands for more than those that end. The others were at their end.
                run.levels -= levels;
                run.at = run.text.len();
                return Ok(());
            }
            levels -= run.levels;
            runs.pop();
        }
        Ok(())
    }

    fn index(&mut self) -> Result<usize> {
        let index = self
            .number()?
            .to_int()
            .and_then(|it| usize::try_from(it).ok());
        index.ok_or_else(|| Stop::Message("array index must be a nonnegative integer".into()))
    }

    fn command(&mut self, command: u8, runs: &mut Vec<Run>) -> Result<()> {
        let Some(run) = runs.last_mut() else {
            return Ok(());
        };
        // The byte after some commands is a name.
        let mut name = || {
            let name = run.text.get(run.at).copied();
            run.at += 1;
            name.ok_or_else(|| Stop::Message("unexpected EOS".into()))
        };
        match command {
            b' ' | b'\t'..=b'\r' => {}
            b'0'..=b'9' | b'A'..=b'F' | b'.' | b'_' => {
                let number = self.read(command, run);
                self.push(number);
            }
            b'#' => {
                let rest = &run.text[run.at..];
                run.at += rest
                    .iter()
                    .position(|it| *it == b'\n')
                    .unwrap_or(rest.len());
            }
            b'[' => {
                let start = run.at;
                let mut depth = 1;
                while depth > 0 {
                    match run.text.get(run.at) {
                        Some(b'[') => depth += 1,
                        Some(b']') => depth -= 1,
                        Some(_) => {}
                        None => return message("unterminated string"),
                    }
                    run.at += 1;
                }
                self.stack
                    .push(Value::Text(run.text[start..run.at - 1].into()));
            }
            b'p' => match self.stack.last() {
                Some(value) => self.show(value, true),
                None => return message("stack empty"),
            },
            b'n' => {
                let value = self.pop()?;
                self.show(&value, false);
            }
            b'P' => match self.pop()? {
                text @ Value::Text(_) => self.show(&text, false),
                Value::Number(number) => {
                    let mut bytes = Vec::new();
                    let base = Num::from(256);
                    let mut rest = number.with_scale(0);
                    while !rest.is_zero() {
                        let digit = rest.rest(&base, 0).to_int().unwrap_or(0);
                        bytes.push(digit.unsigned_abs() as u8);
                        rest = rest.divided(&base, 0);
                    }
                    bytes.reverse();
                    let _ = io::stdout().write_all(&bytes);
                }
            },
            b'f' => self
                .stack
                .iter()
                .rev()
                .for_each(|value| self.show(value, true)),
            b'+' | b'-' | b'*' => {
                let (a, b) = self.numbers()?;
                self.push(match command {
                    b'+' => a.plus(&b),
                    b'-' => a.minus(&b),
                    _ => a.times(&b, self.scale),
                });
            }
            b'/' | b'%' | b'~' => {
                let (a, b) = self.numbers()?;
                if b.is_zero() {
                    self.push(a);
                    self.push(b);
                    let what = if command == b'%' {
                        "remainder"
                    } else {
                        "divide"
                    };
                    return message(format!("{what} by zero"));
                }
                if command != b'%' {
                    self.push(a.divided(&b, self.scale));
                }
                if command != b'/' {
                    self.push(a.rest(&b, self.scale));
                }
            }
            b'^' => {
                let (a, b) = self.numbers()?;
                if !b.minus(&b.with_scale(0)).is_zero() {
                    eprintln!("dc: warning: non-zero scale in exponent");
                }
                let Some(exponent) = b.to_int().filter(|it| it.unsigned_abs() < 1 << 32) else {
                    return message("exponent too large");
                };
                if a.is_zero() && exponent < 0 {
                    return message("divide by zero");
                }
                self.push(a.power(exponent, self.scale));
            }
            b'|' => {
                let by = self.number()?;
                let (base, exponent) = self.numbers()?;
                if by.is_zero() || exponent.is_negative() {
                    let what = if by.is_zero() {
                        "remainder by zero"
                    } else {
                        "negative exponent"
                    };
                    return message(what);
                }
                let two = Num::from(2);
                let mut result = Num::from(1).rest(&by, 0);
                let mut factor = base.with_scale(0).rest(&by, 0);
                let mut left = exponent.with_scale(0);
                while !left.is_zero() {
                    if !left.rest(&two, 0).is_zero() {
                        result = result.times(&factor, 0).rest(&by, 0);
                    }
                    factor = factor.times(&factor, 0).rest(&by, 0);
                    left = left.divided(&two, 0);
                }
                self.push(result);
            }
            b'v' => {
                let number = self.number()?;
                if number.is_negative() {
                    return message("square root of negative number");
                }
                self.push(number.root(self.scale));
            }
            b'c' => self.stack.clear(),
            b'd' => {
                let value = self.stack.last().cloned();
                let value = value.ok_or_else(|| Stop::Message("stack empty".into()))?;
                self.stack.push(value);
            }
            b'r' => {
                let len = self.stack.len();
                if len < 2 {
                    return message("stack empty");
                }
                self.stack.swap(len - 1, len - 2);
            }
            b'R' => {
                let count = self.number()?.to_int().unwrap_or(0);
                let size = (count.unsigned_abs() as usize).min(self.stack.len());
                let start = self.stack.len() - size;
                let part = &mut self.stack[start..];
                match (size, count > 0) {
                    (0, _) => {}
                    (_, true) => part.rotate_left(1),
                    _ => part.rotate_right(1),
                }
            }
            b'z' => self.push(Num::from(self.stack.len() as u64)),
            b's' => {
                let name = name()?;
                self.register(name).value = Some(self.pop()?);
            }
            b'l' => {
                let name = name()?;
                let value = self.register(name).value.clone();
                self.stack
                    .push(value.unwrap_or(Value::Number(Num::default())));
            }
            b'S' => {
                let name = name()?;
                let value = Some(self.pop()?);
                let slot = Slot {
                    value,
                    ..Slot::default()
                };
                self.registers.entry(name).or_default().push(slot);
            }
            b'L' => {
                let name = name()?;
                let slot = self.registers.get_mut(&name).and_then(Vec::pop);
                let Some(value) = slot.and_then(|it| it.value) else {
                    let shown = name as char;
                    return message(format!("stack register '{shown}' (0{name:o}) is empty"));
                };
                self.stack.push(value);
            }
            b':' => {
                let name = name()?;
                let index = self.index()?;
                let value = self.pop()?;
                self.register(name).array.insert(index, value);
            }
            b';' => {
                let name = name()?;
                let index = self.index()?;
                let value = self.register(name).array.get(&index).cloned();
                self.stack
                    .push(value.unwrap_or(Value::Number(Num::default())));
            }
            b'x' => match self.pop()? {
                Value::Text(text) => self.start(text, runs),
                number => self.stack.push(number),
            },
            b'<' | b'>' | b'=' => {
                let name = name()?;
                self.compare(command, false, name, runs)?;
            }
            b'!' => {
                let sign = name()?;
                if b"<>=".contains(&sign) {
                    let name = name()?;
                    return self.compare(sign, true, name, runs);
                }
                let rest = &run.text[run.at - 1..];
                let len = rest
                    .iter()
                    .position(|it| *it == b'\n')
                    .unwrap_or(rest.len());
                let line = String::from_utf8_lossy(&rest[..len]).into_owned();
                run.at += len;
                let _ = io::stdout().flush();
                if let Err(err) = Command::new("sh").args(["-c", &line]).status() {
                    return message(format!("sh: {}", describe(&err)));
                }
            }
            b'i' => match self.number()?.to_int() {
                Some(base @ 2..=16) => self.input_base = base as u32,
                _ => {
                    return message("input base must be a number between 2 and 16 (inclusive)");
                }
            },
            b'o' => match self.number()?.to_int() {
                Some(base @ 2..) => self.output_base = Num::from(base as u64),
                _ => return message("output base must be a number greater than 1"),
            },
            b'k' => match self.number()?.to_int().map(usize::try_from) {
                Some(Ok(scale)) => self.scale = scale,
                _ => return message("scale must be a nonnegative integer"),
            },
            b'I' => self.push(Num::from(u64::from(self.input_base))),
            b'O' => self.push(self.output_base.clone()),
            b'K' => self.push(Num::from(self.scale as u64)),
            b'Z' => {
                let len = match self.pop()? {
                    Value::Text(text) => text.len(),
                    Value::Number(number) => number.len(),
                };
                self.push(Num::from(len as u64));
            }
            b'X' => {
                let scale = match self.pop()? {
                    Value::Text(_) => 0,
                    Value::Number(number) => number.scale(),
                };
                self.push(Num::from(scale as u64));
            }
            b'a' => {
                let byte = match self.pop()? {
                    Value::Text(text) => text.first().copied(),
                    Value::Number(number) => Some(
                        number
                            .with_scale(0)
                            .rest(&Num::from(256), 0)
                            .to_int()
                            .unwrap_or(0) as u8,
                    ),
                };
                self.stack.push(Value::Text(byte.into_iter().collect()));
            }
            b'?' => {
                let mut line = Vec::new();
                let _ = io::stdout().flush();
                let _ = io::stdin().lock().read_until(b'\n', &mut line);
                self.start(line.into(), runs);
            }
            b'q' => self.quit(2, runs)?,
            b'Q' => match self.number()?.to_int().map(usize::try_from) {
                Some(Ok(levels @ 1..)) => {
                    // Not more than there are: this never ends the program.
                    let all = runs.iter().map(|it| it.levels).sum();
                    self.quit(levels.min(all), runs)?;
                }
                _ => return message("Q command requires a number >= 1"),
            },
            other => {
                let shown = match other {
                    b' '..=b'~' => format!("'{}' ", other as char),
                    _ => String::new(),
                };
                return message(format!("{shown}(0{other:o}) unimplemented"));
            }
        }
        Ok(())
    }
}
