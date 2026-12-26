//! Finds the shortest form of an instruction that fits to the operands.

use iced_x86::{
    Code, Encoder, EncodingKind, Instruction, Mnemonic, OpCodeInfo, OpCodeOperandKind as Kind,
    OpKind, Register, RoundingControl,
};

use crate::{
    expression::{Parser, Value},
    names,
    operand::{self, Memory, Operand, Operands},
};

/// How a value that is known later gets into the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// As it is. The highest bit can be part of the number, or its sign.
    Plain,
    /// The processor extends its sign.
    Signed,
    /// As a distance from a place that is so many bytes after its own.
    Relative(u8),
    /// The same for a jump.
    Jump(u8),
}

#[derive(Clone, Debug)]
pub struct Gap {
    pub at: usize,
    pub size: usize,
    pub way: Way,
    pub value: Value,
}

#[derive(Clone, Debug, Default)]
pub struct Encoded {
    pub bytes: Vec<u8>,
    pub gaps: Vec<Gap>,
}

pub enum Result_ {
    Plain(Encoded),
    /// A jump whose distance decides. One of them can be missing.
    Jump {
        near: Option<Encoded>,
        far: Option<Encoded>,
    },
}

/// What is known about an instruction besides its operands.
#[derive(Clone, Copy, Default)]
struct Wish {
    /// The size that belongs to the name in the syntax of AT&T.
    size: Option<u32>,
    /// Also forms with addresses and numbers of 64 bits.
    is_wide: bool,
    encoding: Option<EncodingKind>,
}

const PREFIXES: [(&str, u8); 18] = [
    ("lock", 0xf0),
    ("rep", 0xf3),
    ("repe", 0xf3),
    ("repz", 0xf3),
    ("repne", 0xf2),
    ("repnz", 0xf2),
    ("xacquire", 0xf2),
    ("xrelease", 0xf3),
    ("bnd", 0xf2),
    ("notrack", 0x3e),
    ("data16", 0x66),
    ("addr32", 0x67),
    ("rex64", 0x48),
    ("rex.w", 0x48),
    ("cs", 0x2e),
    ("ds", 0x3e),
    ("fs", 0x64),
    ("gs", 0x65),
];

/// Reads and encodes a line that begins with a name.
pub fn assemble(parser: &mut Parser) -> Result<Result_, String> {
    let mut prefixes = Vec::new();
    let mut wish = Wish::default();
    loop {
        if parser.take_sign("{") {
            wish.encoding = Some(match parser.word().as_deref() {
                Some("vex" | "vex2" | "vex3") => EncodingKind::VEX,
                Some("evex") => EncodingKind::EVEX,
                _ => return Err("only {vex} and {evex} can be in front of an instruction".into()),
            });
            parser.at += 1;
            parser.expect("}")?;
        }
        let Some(word) = parser.word() else {
            if prefixes.is_empty() {
                return Err("the name of an instruction is missing".into());
            }
            parser.finish()?;
            return Ok(Result_::Plain(Encoded {
                bytes: prefixes,
                gaps: Vec::new(),
            }));
        };
        parser.at += 1;
        match PREFIXES.iter().find(|(name, _)| *name == word) {
            Some((_, byte)) => prefixes.push(*byte),
            None => {
                let mut result = named(parser, &word, wish)?;
                let parts = match &mut result {
                    Result_::Plain(only) => [Some(only), None],
                    Result_::Jump { near, far } => [near.as_mut(), far.as_mut()],
                };
                for encoded in parts.into_iter().flatten() {
                    encoded.bytes.splice(0..0, prefixes.iter().copied());
                    for gap in &mut encoded.gaps {
                        gap.at += prefixes.len();
                    }
                }
                return Ok(result);
            }
        }
    }
}

fn is_jump_name(name: &str) -> bool {
    let usual = names::usual(name).0;
    names::is_jump(&usual)
}

fn named(parser: &mut Parser, word: &str, mut wish: Wish) -> Result<Result_, String> {
    let is_intel = parser.is_intel;
    let is_jump = is_jump_name(word)
        || !is_intel && word.strip_suffix('q').is_some_and(is_jump_name) && word != "xbeginq";
    let mut word = word;
    if word == "ret" && parser.word().is_some_and(|next| next == "far") {
        parser.at += 1;
        word = "retf";
    }
    let operands = operand::read(parser, is_jump, !is_intel && !word.starts_with("enter"))?;
    let mut names = Vec::new();
    if word == "movabs" {
        wish.is_wide = true;
        names.push(("mov".into(), wish));
    } else if let Some(size) = word.strip_prefix("movabs").filter(|_| !is_intel) {
        wish.is_wide = true;
        wish.size = size.chars().next().and_then(size_of_suffix);
        names.push(("mov".into(), wish));
    } else if is_intel {
        names.push((word.to_owned(), wish));
        if word == "retfq" {
            wish.size = Some(8);
            names.push(("retf".into(), wish));
        }
    } else {
        names = at_and_t_names(word, &operands, wish);
    }

    let mut problem = None;
    let mut is_known = false;
    for (name, wish) in &names {
        let (usual, last) = names::usual(name);
        let forms = names::forms(&usual);
        is_known |= !forms.is_empty();
        for mut operands in variants(&usual, operands.clone()) {
            if let Some(last) = last {
                operands
                    .list
                    .push(Operand::Immediate(Value::number(last.into())));
            }
            match best(&usual, forms, &operands, *wish) {
                Ok(Some(found)) => return Ok(found),
                Ok(None) => {}
                Err(found) => problem = Some(found),
            }
        }
    }
    Err(problem.unwrap_or_else(|| match is_known {
        true => format!("'{word}' does not exist with these operands"),
        false => format!("there is no instruction '{word}'"),
    }))
}

fn size_of_suffix(suffix: char) -> Option<u32> {
    match suffix {
        'b' => Some(1),
        'w' => Some(2),
        'l' => Some(4),
        'q' => Some(8),
        // Of whole vectors.
        'x' => Some(16),
        'y' => Some(32),
        'z' => Some(64),
        _ => None,
    }
}

/// AT&T puts the size of the operands at the end of the name.
fn at_and_t_names(word: &str, operands: &Operands, wish: Wish) -> Vec<(String, Wish)> {
    let whole = match word {
        "cltq" => "cdqe",
        "cqto" => "cqo",
        "cltd" => "cdq",
        "cwtl" => "cwde",
        "cwtd" => "cwd",
        "cbtw" => "cbw",
        "movsl"
            if operands
                .list
                .iter()
                .all(|one| matches!(one, Operand::Memory(_))) =>
        {
            "movsd"
        }
        "cmpsl" => "cmpsd",
        "lodsl" => "lodsd",
        "stosl" => "stosd",
        "scasl" => "scasd",
        "insl" => "insd",
        "outsl" => "outsd",
        "ljmp" => "jmp",
        "lcall" => "call",
        _ => word,
    };
    // These two are the other way around, by an old mistake that everybody kept.
    let is_backwards = |name: &str| {
        (name.starts_with("fsub") || name.starts_with("fdiv"))
            && !matches!(operands.list[..], [Operand::Memory(_)])
            && !matches!(operands.list[..], [Operand::Register(Register::ST0), ..])
    };
    let turn = |name: &str| match is_backwards(name) {
        true if name.ends_with('p') => match name.strip_suffix("rp") {
            Some(start) => format!("{start}p"),
            None => format!("{}rp", &name[..name.len() - 1]),
        },
        true => match name.strip_suffix('r') {
            Some(start) => start.into(),
            None => format!("{name}r"),
        },
        false => name.into(),
    };
    let mut names = vec![(turn(whole), wish)];
    let mut add = |name: &str, size| {
        let size = Some(size);
        names.push((turn(name), Wish { size, ..wish }));
    };
    for (start, plain) in [("movz", "movzx"), ("movs", "movsx")] {
        if let Some(from) = word
            .strip_prefix(start)
            .and_then(|rest| rest.chars().next())
            && word.len() > start.len()
            && let Some(from) = size_of_suffix(from)
        {
            add(if from == 4 { "movsxd" } else { plain }, from);
        }
    }
    let is_integer = word.starts_with("fi");
    if word.starts_with('f') {
        for (suffix, bytes) in [("ll", 8), ("q", 8), ("t", 10), ("l", 8), ("s", 4), ("w", 2)] {
            let bytes = match suffix {
                "l" if is_integer => 4,
                "s" if is_integer => 2,
                _ => bytes,
            };
            if let Some(name) = word.strip_suffix(suffix) {
                add(name, bytes);
            }
        }
    } else if let Some(last) = word.chars().last()
        && let Some(bytes) = size_of_suffix(last)
    {
        let name = &word[..word.len() - 1];
        match name {
            "ljmp" | "lcall" => add(&name[1..], bytes + 2),
            _ => add(name, bytes),
        }
    }
    names
}

/// The operands as they are, and what else they can mean.
fn variants(name: &str, operands: Operands) -> Vec<Operands> {
    let list = operands.list.clone();
    let mut all = vec![operands.clone()];
    let mut add = |list| {
        all.push(Operands {
            list,
            ..operands.clone()
        })
    };
    let first = Operand::Register(Register::ST0);
    let second = Operand::Register(Register::ST1);
    match &list[..] {
        [one] if matches!(name, "shl" | "shr" | "sar" | "rol" | "ror" | "rcl" | "rcr") => {
            add(vec![one.clone(), Operand::Immediate(Value::number(1))]);
        }
        [to, number @ Operand::Immediate(_)] if name == "imul" => {
            add(vec![to.clone(), to.clone(), number.clone()]);
        }
        [a, b] if matches!(name, "test" | "xchg") => add(vec![b.clone(), a.clone()]),
        [] if name.starts_with('f') => {
            add(vec![second.clone()]);
            add(vec![second, first]);
        }
        [one] if name.starts_with('f') => {
            add(vec![first.clone(), one.clone()]);
            add(vec![one.clone(), first]);
        }
        [Operand::Register(Register::ST0), one] | [one, Operand::Register(Register::ST0)]
            if name.starts_with('f') =>
        {
            add(vec![one.clone()]);
        }
        [all @ .., Operand::Register(Register::XMM0)]
            if matches!(name, "sha256rnds2" | "pblendvb" | "blendvps" | "blendvpd") =>
        {
            add(all.to_vec());
        }
        [Operand::Register(Register::RAX), ..]
            if name.starts_with("invlpg")
                || name.starts_with("vm")
                || matches!(name, "pvalidate" | "clzero") =>
        {
            add(Vec::new());
        }
        // The other operand of an instruction for strings is always the same.
        [Operand::Memory(place)]
            if ["stos", "lods", "scas"]
                .iter()
                .any(|start| name.starts_with(start))
                && matches!(place.base, Some(Register::RDI | Register::RSI))
                && place.index.is_none() =>
        {
            add(Vec::new());
        }
        _ => {}
    }
    all
}

struct Fitting {
    code: Code,
    encoded: Encoded,
    /// The size of the place in memory, when only this form says it.
    size: Option<u32>,
    is_near: Option<bool>,
}

fn best(
    name: &str,
    forms: &[Code],
    operands: &Operands,
    wish: Wish,
) -> Result<Option<Result_>, String> {
    let mut fitting = Vec::new();
    for code in forms {
        if let Some(found) = fit(*code, operands, wish) {
            fitting.push(found);
        }
    }
    // Without a size, 16 bits are not meant.
    let says_16 = wish.size == Some(2)
        || operands.list.iter().any(|operand| match operand {
            Operand::Register(register) => register.is_gpr16() || register.is_segment_register(),
            Operand::Memory(memory) => memory.size == Some(2),
            _ => false,
        });
    let is_16 = |form: &Fitting| form.code.op_code().operand_size() == 16;
    if !says_16 && !fitting.iter().all(is_16) {
        fitting.retain(|form| !is_16(form));
    }
    if let Some(size) = wish.size {
        let has_it = |form: &Fitting| form.code.op_code().operand_size() == size * 8;
        if fitting.iter().any(has_it) {
            fitting.retain(has_it);
        }
    }
    let mut sizes = fitting
        .iter()
        .filter_map(|form| form.size)
        .collect::<Vec<_>>();
    sizes.sort_unstable();
    sizes.dedup();
    if sizes.len() > 1 {
        let size = match name {
            "call" | "jmp" | "push" | "pop" => Some(8),
            // Those that save the state of the old unit for floating point.
            "fldenv" | "fstenv" | "fnstenv" | "fsave" | "fnsave" | "frstor" => sizes.pop(),
            _ => return Err("the size of the place in memory is not known".into()),
        };
        fitting.retain(|form| form.size == size);
    }
    let shortest = |is_near| {
        fitting
            .iter()
            .filter(|form| form.is_near == is_near)
            .min_by_key(|form| form.encoded.bytes.len())
            .map(|form| form.encoded.clone())
    };
    if let Some(only) = shortest(None) {
        return Ok(Some(Result_::Plain(only)));
    }
    let (near, far) = (shortest(Some(true)), shortest(Some(false)));
    Ok((near.is_some() || far.is_some()).then_some(Result_::Jump { near, far }))
}

/// Encodes one form of an instruction when the operands fit to it.
fn fit(code: Code, operands: &Operands, wish: Wish) -> Option<Fitting> {
    let about = code.op_code();
    if wish.encoding.is_some_and(|wish| wish != about.encoding()) {
        return None;
    }
    let mut instruction = Instruction::new();
    instruction.set_code(code);
    let kinds = about.op_kinds();
    let list = &operands.list;
    // Instructions for strings have operands that are always the same.
    let is_silent = list.is_empty() && !kinds.is_empty();
    if list.len() != kinds.len() && !is_silent {
        return None;
    }
    let mut late = Vec::new();
    let mut size = None;
    let mut is_near = None;
    for (index, kind) in kinds.iter().enumerate() {
        let index = index as u32;
        let Some(operand) = list.get(index as usize) else {
            silent(&mut instruction, index, *kind)?;
            continue;
        };
        match operand {
            Operand::Register(register) => {
                if !takes_register(*kind, *register) {
                    return None;
                }
                instruction.try_set_op_kind(index, OpKind::Register).ok()?;
                instruction.try_set_op_register(index, *register).ok()?;
            }
            Operand::Memory(memory) => {
                let string = match kind {
                    Kind::es_rDI => Some((Register::RDI, OpKind::MemoryESRDI)),
                    Kind::seg_rSI => Some((Register::RSI, OpKind::MemorySegRSI)),
                    _ => None,
                };
                if let Some((base, string)) = string {
                    let is_plain = memory.base == Some(base)
                        && memory.index.is_none()
                        && memory.distance == Value::default();
                    if !is_plain {
                        return None;
                    }
                    instruction.set_op_kind(index, string);
                    continue;
                }
                if !takes_memory(*kind, memory, wish) {
                    return None;
                }
                let expected = check_size(about, memory, wish)?;
                if memory.size.is_none() && wish.size.is_none() && memory.copies.is_none() {
                    size = expected;
                }
                place(&mut instruction, index, memory)?;
            }
            Operand::Immediate(value) => {
                let (mut kind, is_exact) = takes_number(*kind, value, wish)?;
                let is_number = |operand: &Operand| matches!(operand, Operand::Immediate(_));
                if kind == OpKind::Immediate8 && list[..index as usize].iter().any(is_number) {
                    kind = OpKind::Immediate8_2nd;
                }
                instruction.try_set_op_kind(index, kind).ok()?;
                let number = value.as_number().unwrap_or(0);
                // The checks above say that the number fits.
                let number = match number > i128::from(i64::MAX) {
                    true => number as u64 as i64,
                    false => number as i64,
                };
                instruction.try_set_immediate_i64(index, number).ok()?;
                if !is_exact {
                    late.push(value.clone());
                }
            }
            Operand::Target(value) => {
                is_near = Some(match kind {
                    Kind::br64_1 => true,
                    Kind::br64_4 | Kind::xbegin_4 => false,
                    _ => return None,
                });
                instruction
                    .try_set_op_kind(index, OpKind::NearBranch64)
                    .ok()?;
                late.push(value.clone());
            }
        }
    }
    decorate(&mut instruction, about, operands)?;

    let mut encoder = Encoder::new(64);
    encoder.encode(&instruction, 0).ok()?;
    let offsets = encoder.get_constant_offsets();
    let mut bytes = encoder.take_buffer();
    let mut gaps = Vec::new();
    let memory = list.iter().find_map(|operand| match operand {
        Operand::Memory(memory) => Some(memory),
        _ => None,
    });
    if let Some(memory) = memory
        && offsets.has_displacement()
    {
        let at = offsets.displacement_offset();
        let is_relative = matches!(memory.base, Some(Register::RIP | Register::EIP));
        let rest = (bytes.len() - at) as u8;
        let way = match (is_relative, offsets.displacement_size()) {
            // A number is the distance itself.
            (true, _) if memory.distance.as_number().is_none() => Way::Relative(rest),
            (_, 8) => Way::Plain,
            _ => Way::Signed,
        };
        if is_relative || memory.distance.as_number().is_none() {
            gaps.push(Gap {
                at,
                size: offsets.displacement_size(),
                way,
                value: memory.distance.clone(),
            });
        }
    }
    for value in late {
        let is_jump = is_near.is_some();
        let size = match is_near {
            Some(true) => 1,
            Some(false) => 4,
            None => offsets.immediate_size(),
        };
        let at = match is_jump {
            true => bytes.len() - size,
            false => offsets.immediate_offset(),
        };
        let is_extended = kinds.contains(&Kind::imm32sex64);
        gaps.push(Gap {
            at,
            size,
            way: match (is_jump, is_extended) {
                (true, _) => Way::Jump(size as u8),
                (false, true) => Way::Signed,
                (false, false) => Way::Plain,
            },
            value,
        });
    }
    for gap in &gaps {
        bytes[gap.at..gap.at + gap.size].fill(0);
    }
    Some(Fitting {
        code,
        encoded: Encoded { bytes, gaps },
        size,
        is_near,
    })
}

fn silent(instruction: &mut Instruction, index: u32, kind: Kind) -> Option<()> {
    let register = match kind {
        Kind::seg_rSI => {
            instruction.set_op_kind(index, OpKind::MemorySegRSI);
            return Some(());
        }
        Kind::es_rDI => {
            instruction.set_op_kind(index, OpKind::MemoryESRDI);
            return Some(());
        }
        Kind::seg_rBX_al => {
            instruction.set_op_kind(index, OpKind::Memory);
            instruction.set_memory_base(Register::RBX);
            instruction.set_memory_index(Register::AL);
            return Some(());
        }
        Kind::al => Register::AL,
        Kind::ax => Register::AX,
        Kind::eax => Register::EAX,
        Kind::rax => Register::RAX,
        Kind::dx => Register::DX,
        _ => return None,
    };
    instruction.set_op_kind(index, OpKind::Register);
    instruction.set_op_register(index, register);
    Some(())
}

fn takes_register(kind: Kind, register: Register) -> bool {
    use Register as R;
    match kind {
        Kind::r8_or_mem | Kind::r8_reg | Kind::r8_opcode => register.is_gpr8(),
        Kind::r16_or_mem | Kind::r16_reg | Kind::r16_reg_mem | Kind::r16_rm | Kind::r16_opcode => {
            register.is_gpr16()
        }
        Kind::r32_or_mem
        | Kind::r32_or_mem_mpx
        | Kind::r32_reg
        | Kind::r32_reg_mem
        | Kind::r32_rm
        | Kind::r32_opcode
        | Kind::r32_vvvv => register.is_gpr32(),
        Kind::r64_or_mem
        | Kind::r64_or_mem_mpx
        | Kind::r64_reg
        | Kind::r64_reg_mem
        | Kind::r64_rm
        | Kind::r64_opcode
        | Kind::r64_vvvv => register.is_gpr64(),
        Kind::seg_reg => register.is_segment_register(),
        Kind::k_or_mem | Kind::k_reg | Kind::kp1_reg | Kind::k_rm | Kind::k_vvvv => register.is_k(),
        Kind::mm_or_mem | Kind::mm_reg | Kind::mm_rm => register.is_mm(),
        Kind::xmm_or_mem
        | Kind::xmm_reg
        | Kind::xmm_rm
        | Kind::xmm_vvvv
        | Kind::xmmp3_vvvv
        | Kind::xmm_is4
        | Kind::xmm_is5 => register.is_xmm(),
        Kind::ymm_or_mem
        | Kind::ymm_reg
        | Kind::ymm_rm
        | Kind::ymm_vvvv
        | Kind::ymm_is4
        | Kind::ymm_is5 => register.is_ymm(),
        Kind::zmm_or_mem | Kind::zmm_reg | Kind::zmm_rm | Kind::zmm_vvvv | Kind::zmmp3_vvvv => {
            register.is_zmm()
        }
        Kind::cr_reg => register.is_cr(),
        Kind::dr_reg => register.is_dr(),
        Kind::tr_reg => register.is_tr(),
        Kind::bnd_reg | Kind::bnd_or_mem_mpx => register.is_bnd(),
        Kind::tmm_reg | Kind::tmm_rm | Kind::tmm_vvvv => register.is_tmm(),
        Kind::es => register == R::ES,
        Kind::cs => register == R::CS,
        Kind::ss => register == R::SS,
        Kind::ds => register == R::DS,
        Kind::fs => register == R::FS,
        Kind::gs => register == R::GS,
        Kind::al => register == R::AL,
        Kind::cl => register == R::CL,
        Kind::ax => register == R::AX,
        Kind::dx => register == R::DX,
        Kind::eax => register == R::EAX,
        Kind::rax => register == R::RAX,
        Kind::st0 => register == R::ST0,
        Kind::sti_opcode => register.is_st(),
        _ => false,
    }
}

fn takes_memory(kind: Kind, memory: &Memory, wish: Wish) -> bool {
    let is_index = |check: fn(Register) -> bool| memory.index.is_some_and(check);
    let is_vector = is_index(|register| register.is_vector_register());
    match kind {
        Kind::mem_vsib32x | Kind::mem_vsib64x => is_index(|register| register.is_xmm()),
        Kind::mem_vsib32y | Kind::mem_vsib64y => is_index(|register| register.is_ymm()),
        Kind::mem_vsib32z | Kind::mem_vsib64z => is_index(|register| register.is_zmm()),
        Kind::mem_offs => {
            let is_far = |number| i32::try_from(number).is_err();
            let is_wide = wish.is_wide || memory.distance.as_number().is_some_and(is_far);
            is_wide && memory.base.is_none() && memory.index.is_none()
        }
        Kind::mem
        | Kind::mem_mpx
        | Kind::mem_mib
        | Kind::sibmem
        | Kind::r8_or_mem
        | Kind::r16_or_mem
        | Kind::r32_or_mem
        | Kind::r32_or_mem_mpx
        | Kind::r64_or_mem
        | Kind::r64_or_mem_mpx
        | Kind::mm_or_mem
        | Kind::xmm_or_mem
        | Kind::ymm_or_mem
        | Kind::zmm_or_mem
        | Kind::bnd_or_mem_mpx
        | Kind::k_or_mem => !is_vector && !wish.is_wide,
        _ => false,
    }
}

/// Whether the size that was given fits, and the one that the form has.
fn check_size(about: &OpCodeInfo, memory: &Memory, wish: Wish) -> Option<Option<u32>> {
    let whole = about.memory_size().size() as u32;
    let given = memory.size.or(wish.size);
    let expected = match memory.copies {
        Some(copies) => {
            let one = about.broadcast_memory_size().size() as u32;
            if !about.can_broadcast() || one == 0 || whole / one != copies {
                return None;
            }
            one
        }
        None => whole,
    };
    // Some have no size, such as `lea`, and for some it is the one of a register.
    let has_other = matches!(
        about.mnemonic(),
        Mnemonic::Lgdt | Mnemonic::Lidt | Mnemonic::Sgdt | Mnemonic::Sidt
    );
    let is_of_register = memory.size.is_none()
        && matches!(
            about.mnemonic(),
            Mnemonic::Lss | Mnemonic::Lfs | Mnemonic::Lgs | Mnemonic::Lar | Mnemonic::Lsl
        );
    if expected == 0 || has_other || is_of_register {
        return Some(None);
    }
    match given {
        // The end of the name is about all of them.
        Some(given) if memory.size.is_none() && memory.copies.is_some() => {
            (given == whole || given == expected).then_some(Some(expected))
        }
        Some(given) if given != expected => None,
        _ => Some(Some(expected)),
    }
}

fn place(instruction: &mut Instruction, index: u32, memory: &Memory) -> Option<()> {
    instruction.try_set_op_kind(index, OpKind::Memory).ok()?;
    instruction.set_segment_prefix(memory.segment.unwrap_or(Register::None));
    instruction.set_memory_base(memory.base.unwrap_or(Register::None));
    instruction.set_memory_index(memory.index.unwrap_or(Register::None));
    instruction.set_memory_index_scale(memory.scale);
    instruction.set_is_broadcast(memory.copies.is_some());
    let is_short = [memory.base, memory.index]
        .iter()
        .flatten()
        .any(|register| register.is_gpr32());
    let widest = if is_short || memory.base == Some(Register::EIP) {
        4
    } else {
        8
    };
    let has_base = memory.base.is_some();
    if matches!(memory.base, Some(Register::RIP | Register::EIP)) {
        instruction.set_memory_displ_size(widest);
        return Some(());
    }
    match memory.distance.as_number() {
        Some(0) if has_base => instruction.set_memory_displ_size(0),
        Some(number) => {
            let number = i64::try_from(number)
                .ok()
                .or(u64::try_from(number).ok().map(|n| n as i64))?;
            instruction.set_memory_displacement64(number as u64);
            // The encoder takes one byte when that is enough.
            instruction.set_memory_displ_size(if has_base { 1 } else { widest });
        }
        // Any number that needs all four bytes.
        None => {
            instruction.set_memory_displacement64(0x1234_5678);
            instruction.set_memory_displ_size(widest);
        }
    }
    Some(())
}

/// How a form holds a number, and whether the number is already known.
fn takes_number(kind: Kind, value: &Value, wish: Wish) -> Option<(OpKind, bool)> {
    let Some(number) = value.as_number() else {
        let kind = match kind {
            Kind::imm8 => OpKind::Immediate8,
            Kind::imm16 => OpKind::Immediate16,
            Kind::imm32 => OpKind::Immediate32,
            Kind::imm32sex64 if !wish.is_wide => OpKind::Immediate32to64,
            Kind::imm64 if wish.is_wide => OpKind::Immediate64,
            _ => return None,
        };
        return Some((kind, false));
    };
    // A number with a sign, or the same bits without one.
    let is_in = |bits: u32| {
        let limit = 1_i128 << bits;
        (-limit / 2..limit).contains(&number)
    };
    let is_extended = |from: u32, to: u32| {
        let signed = match number >= 1_i128 << (to - 1) {
            true => number - (1_i128 << to),
            false => number,
        };
        let limit = 1_i128 << (from - 1);
        is_in(to) && (-limit..limit).contains(&signed)
    };
    let (kind, fits) = match kind {
        Kind::imm8 => (OpKind::Immediate8, is_in(8)),
        Kind::imm4_m2z => (OpKind::Immediate8, (0..16).contains(&number)),
        Kind::imm8_const_1 => (OpKind::Immediate8, number == 1),
        Kind::imm8sex16 => (OpKind::Immediate8to16, is_extended(8, 16)),
        Kind::imm8sex32 => (OpKind::Immediate8to32, is_extended(8, 32)),
        Kind::imm8sex64 => (OpKind::Immediate8to64, is_extended(8, 64)),
        Kind::imm16 => (OpKind::Immediate16, is_in(16)),
        Kind::imm32 => (OpKind::Immediate32, is_in(32)),
        Kind::imm32sex64 => (
            OpKind::Immediate32to64,
            is_extended(32, 64) && !wish.is_wide,
        ),
        Kind::imm64 => (OpKind::Immediate64, is_in(64)),
        _ => return None,
    };
    fits.then_some((kind, true))
}

fn decorate(instruction: &mut Instruction, about: &OpCodeInfo, operands: &Operands) -> Option<()> {
    if let Some(mask) = operands.mask {
        if !about.can_use_op_mask_register() {
            return None;
        }
        instruction.set_op_mask(mask);
    } else if about.require_op_mask_register() {
        return None;
    }
    if operands.is_zeroing {
        if !about.can_use_zeroing_masking() {
            return None;
        }
        instruction.set_zeroing_masking(true);
    }
    if let Some(rounding) = operands
        .rounding
        .filter(|how| *how != RoundingControl::None)
    {
        if !about.can_use_rounding_control() {
            return None;
        }
        instruction.set_rounding_control(rounding);
    } else if operands.ignores_exceptions {
        if !about.can_suppress_all_exceptions() {
            return None;
        }
        instruction.set_suppress_all_exceptions(true);
    }
    Some(())
}
