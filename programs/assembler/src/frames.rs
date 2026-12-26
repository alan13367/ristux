//! `.cfi_*`: how to get from each place in a function back to the one that called it. They become
//! the section `.eh_frame`, which is used after a panic.

use iced_x86::Register;

use crate::{
    expression::{Parser, Symbols, Token, Value},
    instruction::Way,
    operand,
    program::Program,
};

#[derive(Default)]
struct Frame {
    start: String,
    end: Option<String>,
    is_signal: bool,
    /// The function that decides what happens after a panic, and how its address is written.
    personality: Option<(u8, Value)>,
    /// What this function reads.
    data: Option<(u8, Value)>,
    steps: Vec<Step>,
}

enum Step {
    /// The next ones are about this place and what follows.
    At(String),
    Bytes(Vec<u8>),
}

#[derive(Default)]
pub struct Frames {
    done: Vec<Frame>,
    open: Option<Frame>,
    /// How far the place that the registers were saved from is away from the stack pointer.
    distance: i128,
    kept: Vec<i128>,
}

const ADVANCE_4: u8 = 0x04;

impl Frames {
    /// Handles a line that begins with `.cfi_`, of which this is the rest.
    pub fn line(&mut self, what: &str, parser: &mut Parser) -> Result<(), String> {
        match what {
            "sections" => {
                parser.at = parser.tokens.len();
                return Ok(());
            }
            "startproc" => {
                if self.open.is_some() {
                    return Err("the last function has no .cfi_endproc".into());
                }
                // `simple` leaves out what is true at the start of each function; we always
                // have it.
                if parser.word().is_some() {
                    parser.at += 1;
                }
                self.distance = 8;
                self.open = Some(Frame {
                    start: parser.symbols.here(),
                    ..Frame::default()
                });
                return Ok(());
            }
            _ => {}
        }
        let mut frame = self.open.take().ok_or(".cfi_startproc is missing")?;
        if what == "endproc" {
            frame.end = Some(parser.symbols.here());
            self.done.push(frame);
            return Ok(());
        }
        let result = self.step(&mut frame, what, parser);
        self.open = Some(frame);
        result
    }

    fn step(&mut self, frame: &mut Frame, what: &str, parser: &mut Parser) -> Result<(), String> {
        let mut bytes = Vec::new();
        match what {
            "signal_frame" => frame.is_signal = true,
            "personality" | "lsda" => {
                let encoding = parser.number()? as u8;
                if encoding == 0xff {
                    return Ok(());
                }
                parser.expect(",")?;
                let value = Some((encoding, parser.value()?));
                match what {
                    "personality" => frame.personality = value,
                    _ => frame.data = value,
                }
            }
            "def_cfa" => {
                let register = register(parser)?;
                parser.expect(",")?;
                self.distance = parser.number()?;
                bytes.push(0x0c);
                unsigned(&mut bytes, register);
                self.push_distance(&mut bytes)?;
            }
            "def_cfa_register" => {
                bytes.push(0x0d);
                unsigned(&mut bytes, register(parser)?);
            }
            "def_cfa_offset" | "adjust_cfa_offset" => {
                let number = parser.number()?;
                self.distance = match what {
                    "def_cfa_offset" => number,
                    _ => self.distance + number,
                };
                bytes.push(0x0e);
                self.push_distance(&mut bytes)?;
            }
            "offset" | "rel_offset" => {
                let register = register(parser)?;
                parser.expect(",")?;
                let mut offset = parser.number()?;
                if what == "rel_offset" {
                    offset -= self.distance;
                }
                if offset % 8 != 0 {
                    return Err("registers are saved in steps of eight bytes".into());
                }
                let offset = offset / -8;
                if offset < 0 {
                    bytes.push(0x11);
                    unsigned(&mut bytes, register);
                    signed(&mut bytes, offset);
                } else {
                    bytes.push(0x80 | register as u8);
                    unsigned(&mut bytes, offset as u64);
                }
            }
            "register" => {
                bytes.push(0x09);
                unsigned(&mut bytes, register(parser)?);
                parser.expect(",")?;
                unsigned(&mut bytes, register(parser)?);
            }
            "restore" => bytes.push(0xc0 | register(parser)? as u8),
            "undefined" => {
                bytes.push(0x07);
                unsigned(&mut bytes, register(parser)?);
            }
            "same_value" => {
                bytes.push(0x08);
                unsigned(&mut bytes, register(parser)?);
            }
            "remember_state" => {
                self.kept.push(self.distance);
                bytes.push(0x0a);
            }
            "restore_state" => {
                self.distance = self.kept.pop().ok_or(".cfi_remember_state is missing")?;
                bytes.push(0x0b);
            }
            "escape" => loop {
                bytes.push(parser.number()? as u8);
                if !parser.take_sign(",") {
                    break;
                }
            },
            other => return Err(format!("'.cfi_{other}' is not supported")),
        }
        if !bytes.is_empty() {
            frame.steps.push(Step::At(parser.symbols.here()));
            frame.steps.push(Step::Bytes(bytes));
        }
        Ok(())
    }

    fn push_distance(&self, bytes: &mut Vec<u8>) -> Result<(), String> {
        let distance = u64::try_from(self.distance);
        unsigned(
            bytes,
            distance.map_err(|_| "the distance is below the stack")?,
        );
        Ok(())
    }

    /// Writes the section.
    pub fn finish(self, program: &mut Program) -> Result<(), String> {
        if self.open.is_some() {
            return Err(".cfi_endproc is missing".into());
        }
        if self.done.is_empty() {
            return Ok(());
        }
        program.select(".eh_frame", None);
        program.section().align = 8;
        for frame in self.done {
            let common = program.here();
            let start = begin(program)?;
            program.push(&[0, 0, 0, 0, 1]);
            let mut letters = b"zR".to_vec();
            if frame.personality.is_some() {
                letters.push(b'P');
            }
            if frame.data.is_some() {
                letters.push(b'L');
            }
            if frame.is_signal {
                letters.push(b'S');
            }
            letters.push(0);
            program.push(&letters);
            // Code in steps of one byte, data in steps of -8, and the address to return to.
            program.push(&[1, 0x78, 16]);
            let personality = frame
                .personality
                .as_ref()
                .map(|(encoding, _)| size(*encoding));
            let personality = personality.transpose()?.map_or(0, |size| 1 + size);
            program.push(&[
                (1 + personality + usize::from(frame.data.is_some())) as u8,
                0x1b,
            ]);
            if let Some((encoding, value)) = &frame.personality {
                program.push(&[*encoding]);
                push_address(program, *encoding, value)?;
            }
            if let Some((encoding, _)) = &frame.data {
                program.push(&[*encoding]);
            }
            program.push(&[0x0c, 7, 8, 0x90, 1]);
            end(program, start)?;

            let start = begin(program)?;
            let mut distance = Value::symbol(program.here());
            distance.minus = Some(common);
            program.push_value(distance, 4, Way::Plain)?;
            program.push_value(Value::symbol(&*frame.start), 4, Way::Relative(0))?;
            let last = frame.end.unwrap_or_default();
            program.push_value(between(&last, &frame.start), 4, Way::Plain)?;
            let data = (frame.data.as_ref())
                .map(|(encoding, _)| size(*encoding))
                .transpose()?;
            program.push(&[data.unwrap_or(0) as u8]);
            if let Some((encoding, value)) = &frame.data {
                push_address(program, *encoding, value)?;
            }
            let mut before = frame.start;
            for step in frame.steps {
                match step {
                    Step::At(place) if program.known(&between(&place, &before)) == Some(0) => {}
                    Step::At(place) => {
                        program.push(&[ADVANCE_4]);
                        program.push_value(between(&place, &before), 4, Way::Plain)?;
                        before = place;
                    }
                    Step::Bytes(bytes) => program.push(&bytes),
                }
            }
            end(program, start)?;
        }
        Ok(())
    }
}

fn between(end: &str, start: &str) -> Value {
    Value {
        minus: Some(start.into()),
        ..Value::symbol(end)
    }
}

/// Leaves room for the length of a part, which is only known at its end.
fn begin(program: &mut Program) -> Result<String, String> {
    let end = format!(".L frame {}", program.here());
    let start = format!("{end} start");
    program.push_value(between(&end, &start), 4, Way::Plain)?;
    program.define(&start)?;
    Ok(end)
}

fn end(program: &mut Program, end: String) -> Result<(), String> {
    let place = program.place();
    program.push(&vec![
        0;
        (place.offset.next_multiple_of(8) - place.offset)
            as usize
    ]);
    program.define(&end)
}

fn size(encoding: u8) -> Result<usize, String> {
    match encoding & 0x0f {
        0x00 | 0x04 | 0x0c => Ok(8),
        0x03 | 0x0b => Ok(4),
        0x02 | 0x0a => Ok(2),
        _ => Err("such an address is not supported".into()),
    }
}

fn push_address(program: &mut Program, encoding: u8, value: &Value) -> Result<(), String> {
    let way = match encoding & 0x70 {
        0x00 => Way::Plain,
        0x10 => Way::Relative(0),
        _ => return Err("such an address is not supported".into()),
    };
    program.push_value(value.clone(), size(encoding)?, way)
}

/// The number of a register, which has its own order here.
fn register(parser: &mut Parser) -> Result<u64, String> {
    if let Some(Token::Number(number @ 0..=63)) = parser.peek() {
        let number = *number as u64;
        parser.at += 1;
        return Ok(number);
    }
    let register = match parser.is_sign("%") {
        true => operand::percent(parser)?,
        false => {
            let word = parser.word().ok_or("a register is missing")?;
            parser.at += 1;
            (parser.register(&word)?).ok_or_else(|| format!("there is no register '{word}'"))?
        }
    };
    const ORDER: [Register; 17] = [
        Register::RAX,
        Register::RDX,
        Register::RCX,
        Register::RBX,
        Register::RSI,
        Register::RDI,
        Register::RBP,
        Register::RSP,
        Register::R8,
        Register::R9,
        Register::R10,
        Register::R11,
        Register::R12,
        Register::R13,
        Register::R14,
        Register::R15,
        Register::RIP,
    ];
    let number = ORDER.iter().position(|known| *known == register);
    (number.map(|number| number as u64)).ok_or_else(|| "this register is not saved".into())
}

fn unsigned(bytes: &mut Vec<u8>, mut number: u64) {
    while number > 0x7f {
        bytes.push(number as u8 | 0x80);
        number >>= 7;
    }
    bytes.push(number as u8);
}

fn signed(bytes: &mut Vec<u8>, mut number: i128) {
    loop {
        let byte = number as u8 & 0x7f;
        number >>= 7;
        let is_last = number == 0 && byte & 0x40 == 0 || number == -1 && byte & 0x40 != 0;
        bytes.push(byte | if is_last { 0 } else { 0x80 });
        if is_last {
            return;
        }
    }
}
