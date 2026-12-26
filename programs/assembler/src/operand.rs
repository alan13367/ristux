//! Operands, in the syntax of Intel and in that of AT&T.

use iced_x86::{Register, RoundingControl};

use crate::{
    expression::{Parser, Sum, Token, Value},
    names,
};

#[derive(Clone, Debug, Default)]
pub struct Memory {
    pub segment: Option<Register>,
    pub base: Option<Register>,
    pub index: Option<Register>,
    pub scale: u32,
    pub distance: Value,
    /// How many bytes are there, when it was said.
    pub size: Option<u32>,
    /// One value is used so many times.
    pub copies: Option<u32>,
}

#[derive(Clone, Debug)]
pub enum Operand {
    Register(Register),
    Memory(Memory),
    Immediate(Value),
    /// Where to jump to.
    Target(Value),
}

#[derive(Clone, Debug, Default)]
pub struct Operands {
    pub list: Vec<Operand>,
    pub mask: Option<Register>,
    pub is_zeroing: bool,
    pub rounding: Option<RoundingControl>,
    pub ignores_exceptions: bool,
}

pub fn read(parser: &mut Parser, is_jump: bool, is_turned: bool) -> Result<Operands, String> {
    let mut operands = Operands::default();
    while !parser.is_at_end() {
        // The rounding is on its own.
        if !parser.is_sign("{") {
            let operand = match parser.is_intel {
                true => intel(parser, is_jump)?,
                false => at_and_t(parser, is_jump)?,
            };
            operands.list.push(operand);
        }
        while parser.take_sign("{") {
            decoration(parser, &mut operands)?;
        }
        if !parser.is_at_end() {
            parser.expect(",")?;
            if parser.is_at_end() {
                return Err("an operand is missing".into());
            }
        }
    }
    if is_turned {
        operands.list.reverse();
    }
    Ok(operands)
}

/// What is in `{...}` after an operand.
fn decoration(parser: &mut Parser, operands: &mut Operands) -> Result<(), String> {
    let mut text = String::new();
    while !parser.take_sign("}") {
        match parser.peek().ok_or("'}' is missing")? {
            Token::Name(name) => text += &name.to_ascii_lowercase(),
            Token::Number(number) => text += &number.to_string(),
            Token::Sign(sign) => text += sign,
            _ => return Err("this cannot be in '{}'".into()),
        }
        parser.at += 1;
    }
    let mut round = |how| {
        operands.rounding = Some(how);
        operands.ignores_exceptions = true;
    };
    match text.trim_start_matches('%') {
        "z" => operands.is_zeroing = true,
        "sae" => operands.ignores_exceptions = true,
        "rn-sae" => round(RoundingControl::RoundToNearest),
        "rd-sae" => round(RoundingControl::RoundDown),
        "ru-sae" => round(RoundingControl::RoundUp),
        "rz-sae" => round(RoundingControl::RoundTowardZero),
        other => {
            if let Some(register) = names::register(other).filter(|register| register.is_k()) {
                operands.mask = Some(register);
            } else if let Some(count) = other.strip_prefix("1to").and_then(|n| n.parse().ok())
                && let Some(Operand::Memory(memory)) = operands.list.last_mut()
            {
                memory.copies = Some(count);
            } else {
                return Err(format!("'{{{other}}}' is not known"));
            }
        }
    }
    Ok(())
}

/// Puts the registers of a sum into the places that an address has for them.
fn address(sum: Sum, size: Option<u32>) -> Result<Memory, String> {
    let mut memory = Memory {
        segment: sum.segment,
        scale: 1,
        distance: sum.value,
        size,
        ..Memory::default()
    };
    if sum.registers.len() > 2 {
        return Err("an address has at most two registers".into());
    }
    let is_vector = |register: Register| register.is_vector_register();
    for (register, times) in sum.registers {
        let is_index = times != 1 || memory.base.is_some() || is_vector(register);
        if !is_index {
            memory.base = Some(register);
        } else if memory.index.is_none() {
            memory.index = Some(register);
            memory.scale = u32::try_from(times).unwrap_or(0);
        } else if memory.base.is_none() && memory.scale == 1 && !is_vector(register) {
            memory.base = Some(register);
        } else {
            return Err("an address can multiply only one register".into());
        }
    }
    if !matches!(memory.scale, 1 | 2 | 4 | 8) {
        return Err("a register can be multiplied by 1, 2, 4, or 8 here".into());
    }
    let is_stack = |register| matches!(register, Some(Register::RSP | Register::ESP));
    if is_stack(memory.index) {
        if memory.scale != 1 || is_stack(memory.base) {
            return Err("the stack pointer cannot be the index".into());
        }
        std::mem::swap(&mut memory.base, &mut memory.index);
    }
    Ok(memory)
}

fn size_of(word: &str) -> Option<u32> {
    Some(match word {
        "byte" => 1,
        "word" => 2,
        "dword" => 4,
        "fword" => 6,
        "qword" | "mmword" => 8,
        "tbyte" | "xword" => 10,
        "oword" | "xmmword" => 16,
        "ymmword" => 32,
        "zmmword" => 64,
        _ => return None,
    })
}

fn intel(parser: &mut Parser, is_jump: bool) -> Result<Operand, String> {
    let mut size = None;
    let mut is_place = false;
    while let Some(word) = parser.word() {
        let is_followed_by_ptr = matches!(parser.tokens.get(parser.at + 1),
            Some(Token::Name(next)) if next.eq_ignore_ascii_case("ptr"));
        if let Some(bytes) = size_of(&word).filter(|_| is_followed_by_ptr) {
            size = Some(bytes);
            is_place = true;
            parser.at += 2;
        } else if matches!(word.as_str(), "short" | "near" | "far") && is_jump {
            parser.at += 1 + usize::from(is_followed_by_ptr);
        } else {
            break;
        }
    }
    let sum = parser.sum()?;
    if let [(register, 1)] = sum.registers[..]
        && !sum.is_address
        && !is_place
        && sum.value == Value::default()
    {
        return Ok(Operand::Register(register));
    }
    if !sum.registers.is_empty() && !sum.is_address {
        return Err("a register cannot be used like this".into());
    }
    let is_number = sum.value.plus.is_none() || sum.is_offset || sum.value.minus.is_some();
    if sum.is_address || is_place {
        return Ok(Operand::Memory(address(sum, size)?));
    }
    Ok(match (is_jump, is_number) {
        (true, _) => Operand::Target(sum.value),
        (false, true) => Operand::Immediate(sum.value),
        // As with the assembler of Intel, a name stands for what is there.
        (false, false) => Operand::Memory(address(sum, size)?),
    })
}

fn at_and_t(parser: &mut Parser, is_jump: bool) -> Result<Operand, String> {
    if parser.take_sign("$") {
        return Ok(Operand::Immediate(parser.value()?));
    }
    let is_indirect = parser.take_sign("*");
    let mut segment = None;
    if parser.is_sign("%") {
        let register = percent(parser)?;
        if !register.is_segment_register() || !parser.take_sign(":") {
            return Ok(Operand::Register(register));
        }
        segment = Some(register);
    }
    // `(%rax)` has no distance, and `(2+3)(%rax)` has one.
    let has_none = parser.is_sign("(")
        && matches!(
            parser.tokens.get(parser.at + 1),
            Some(Token::Sign("%" | ","))
        );
    let distance = match has_none {
        true => Value::default(),
        false => parser.value()?,
    };
    if is_jump && !is_indirect && segment.is_none() && !parser.is_sign("(") {
        return Ok(Operand::Target(distance));
    }
    let mut memory = Memory {
        segment,
        distance,
        scale: 1,
        ..Memory::default()
    };
    if parser.take_sign("(") {
        if parser.is_sign("%") {
            memory.base = Some(percent(parser)?);
        }
        if parser.take_sign(",") {
            if parser.is_sign("%") {
                memory.index = Some(percent(parser)?);
            }
            if parser.take_sign(",") {
                memory.scale = u32::try_from(parser.number()?)
                    .ok()
                    .filter(|scale| matches!(scale, 1 | 2 | 4 | 8))
                    .ok_or("a register can be multiplied by 1, 2, 4, or 8 here")?;
            }
        }
        parser.expect(")")?;
    }
    if matches!(memory.index, Some(Register::RSP | Register::ESP)) {
        return Err("the stack pointer cannot be the index".into());
    }
    Ok(Operand::Memory(memory))
}

pub fn percent(parser: &mut Parser) -> Result<Register, String> {
    parser.expect("%")?;
    let word = parser.word().ok_or("a register is missing after '%'")?;
    parser.at += 1;
    (parser.register(&word)?).ok_or_else(|| format!("there is no register '{word}'"))
}
