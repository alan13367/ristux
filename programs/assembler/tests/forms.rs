//! Every form of every instruction, written by the crate that also knows how to read them.

use iced_x86::{
    Code, Decoder, DecoderOptions, Encoder, EncodingKind, Formatter, GasFormatter, Instruction,
    IntelFormatter, OpCodeOperandKind as Kind, OpKind, Register,
};

/// The bytes in the section `.text`, which is the first one.
fn text_of(object: &[u8]) -> Vec<u8> {
    let number = |at: usize| u64::from_le_bytes(object[at..at + 8].try_into().unwrap()) as usize;
    let header = number(40) + 64;
    object[number(header + 24)..][..number(header + 32)].to_vec()
}

fn assembled(source: &str) -> Result<Vec<u8>, String> {
    let object = ristux_assembler::assemble(source).map_err(|errors| errors[0].message.clone())?;
    Ok(text_of(&object))
}

/// An instruction with this form. With `in_memory`, what can be in memory is there.
fn example(code: Code, in_memory: bool) -> Option<Vec<u8>> {
    use Register as R;
    let about = code.op_code();
    let is_strange = about.op_kinds().iter().any(|kind| {
        matches!(
            kind,
            Kind::br16_1 | Kind::br16_2 | Kind::xbegin_2 | Kind::brdisp_2 | Kind::brdisp_4
        )
    });
    if !about.is_instruction()
        || !about.mode64()
        || is_strange
        || about.is_reserved_nop()
        || about.encoding() == EncodingKind::MVEX
        || format!("{code:?}").starts_with("VEX_KNC")
    {
        return None;
    }
    let mut instruction = Instruction::new();
    instruction.set_code(code);
    let mut has_memory = false;
    for (index, kind) in about.op_kinds().iter().enumerate() {
        let index = index as u32;
        // Different numbers show when two operands were exchanged.
        let next = |first: Register| first + index;
        let mut memory = |vector: Option<Register>| {
            instruction.set_op_kind(index, OpKind::Memory);
            instruction.set_memory_base(R::RBX);
            instruction.set_memory_index(vector.unwrap_or(R::R9));
            instruction.set_memory_index_scale(4);
            instruction.set_memory_displacement64(0x1230);
            instruction.set_memory_displ_size(8);
            has_memory = true;
        };
        let register = match kind {
            Kind::mem | Kind::mem_mpx | Kind::mem_mib | Kind::sibmem => {
                memory(None);
                continue;
            }
            Kind::mem_vsib32x | Kind::mem_vsib64x => {
                memory(Some(R::XMM7));
                continue;
            }
            Kind::mem_vsib32y | Kind::mem_vsib64y => {
                memory(Some(R::YMM7));
                continue;
            }
            Kind::mem_vsib32z | Kind::mem_vsib64z => {
                memory(Some(R::ZMM7));
                continue;
            }
            Kind::r8_or_mem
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
            | Kind::k_or_mem
                if in_memory =>
            {
                memory(None);
                continue;
            }
            Kind::mem_offs => {
                instruction.set_op_kind(index, OpKind::Memory);
                instruction.set_memory_displacement64(0x1234_5678_9abc_def0);
                instruction.set_memory_displ_size(8);
                has_memory = true;
                continue;
            }
            Kind::imm4_m2z | Kind::imm8_const_1 => {
                instruction.set_op_kind(index, OpKind::Immediate8);
                instruction.set_immediate8(1);
                continue;
            }
            Kind::imm8 => {
                let is_second = instruction
                    .op_kinds()
                    .any(|kind| matches!(kind, OpKind::Immediate8 | OpKind::Immediate16));
                match is_second {
                    true => {
                        instruction.set_op_kind(index, OpKind::Immediate8_2nd);
                        instruction.set_immediate8_2nd(5);
                    }
                    false => {
                        instruction.set_op_kind(index, OpKind::Immediate8);
                        instruction.set_immediate8(0x5a);
                    }
                }
                continue;
            }
            Kind::imm8sex16 => {
                instruction.set_op_kind(index, OpKind::Immediate8to16);
                instruction.set_immediate8to16(-9);
                continue;
            }
            Kind::imm8sex32 => {
                instruction.set_op_kind(index, OpKind::Immediate8to32);
                instruction.set_immediate8to32(-9);
                continue;
            }
            Kind::imm8sex64 => {
                instruction.set_op_kind(index, OpKind::Immediate8to64);
                instruction.set_immediate8to64(-9);
                continue;
            }
            Kind::imm16 => {
                instruction.set_op_kind(index, OpKind::Immediate16);
                instruction.set_immediate16(0x4321);
                continue;
            }
            Kind::imm32 => {
                instruction.set_op_kind(index, OpKind::Immediate32);
                instruction.set_immediate32(0x8765_4321);
                continue;
            }
            Kind::imm32sex64 => {
                instruction.set_op_kind(index, OpKind::Immediate32to64);
                instruction.set_immediate32to64(-0x1234_5678);
                continue;
            }
            Kind::imm64 => {
                instruction.set_op_kind(index, OpKind::Immediate64);
                instruction.set_immediate64(0x8765_4321_0fed_cba9);
                continue;
            }
            Kind::seg_rSI => {
                instruction.set_op_kind(index, OpKind::MemorySegRSI);
                continue;
            }
            Kind::es_rDI => {
                instruction.set_op_kind(index, OpKind::MemoryESRDI);
                continue;
            }
            Kind::r8_or_mem | Kind::r8_reg | Kind::r8_opcode => next(R::R9L),
            Kind::r16_or_mem
            | Kind::r16_reg
            | Kind::r16_reg_mem
            | Kind::r16_rm
            | Kind::r16_opcode => next(R::R9W),
            Kind::r32_or_mem
            | Kind::r32_or_mem_mpx
            | Kind::r32_reg
            | Kind::r32_reg_mem
            | Kind::r32_rm
            | Kind::r32_opcode
            | Kind::r32_vvvv => next(R::R9D),
            Kind::r64_or_mem
            | Kind::r64_or_mem_mpx
            | Kind::r64_reg
            | Kind::r64_reg_mem
            | Kind::r64_rm
            | Kind::r64_opcode
            | Kind::r64_vvvv => next(R::R9),
            Kind::seg_reg => R::FS,
            Kind::k_or_mem | Kind::k_reg | Kind::k_rm | Kind::k_vvvv => next(R::K2),
            Kind::kp1_reg => R::K4,
            Kind::mm_or_mem | Kind::mm_reg | Kind::mm_rm => next(R::MM2),
            Kind::xmm_or_mem
            | Kind::xmm_reg
            | Kind::xmm_rm
            | Kind::xmm_vvvv
            | Kind::xmm_is4
            | Kind::xmm_is5 => next(R::XMM2),
            Kind::xmmp3_vvvv => R::XMM4,
            Kind::ymm_or_mem
            | Kind::ymm_reg
            | Kind::ymm_rm
            | Kind::ymm_vvvv
            | Kind::ymm_is4
            | Kind::ymm_is5 => next(R::YMM2),
            Kind::zmm_or_mem | Kind::zmm_reg | Kind::zmm_rm | Kind::zmm_vvvv => next(R::ZMM2),
            Kind::zmmp3_vvvv => R::ZMM4,
            Kind::cr_reg => R::CR3,
            Kind::dr_reg => R::DR7,
            Kind::bnd_reg => next(R::BND0),
            Kind::tmm_reg | Kind::tmm_rm | Kind::tmm_vvvv => next(R::TMM2),
            Kind::es => R::ES,
            Kind::cs => R::CS,
            Kind::ss => R::SS,
            Kind::ds => R::DS,
            Kind::fs => R::FS,
            Kind::gs => R::GS,
            Kind::al => R::AL,
            Kind::cl => R::CL,
            Kind::ax => R::AX,
            Kind::dx => R::DX,
            Kind::eax => R::EAX,
            Kind::rax => R::RAX,
            Kind::st0 => R::ST0,
            Kind::sti_opcode => R::ST3,
            _ => return None,
        };
        instruction.set_op_kind(index, OpKind::Register);
        instruction.set_op_register(index, register);
    }
    if in_memory && !has_memory {
        return None;
    }
    if about.require_op_mask_register() {
        instruction.set_op_mask(R::K3);
    }
    let mut encoder = Encoder::new(64);
    encoder.encode(&instruction, 0).ok()?;
    Some(encoder.take_buffer())
}

fn text(bytes: &[u8], is_intel: bool) -> String {
    let mut decoder = Decoder::new(64, bytes, DecoderOptions::MPX | DecoderOptions::MOV_TR);
    let mut text = String::new();
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if !text.is_empty() {
            text += "; ";
        }
        match is_intel {
            true => {
                let mut formatter = IntelFormatter::new();
                let options = formatter.options_mut();
                options.set_hex_prefix("0x");
                options.set_hex_suffix("");
                options.set_rip_relative_addresses(true);
                options.set_memory_size_options(iced_x86::MemorySizeOptions::Always);
                formatter.format(&instruction, &mut text);
            }
            false => {
                let mut formatter = GasFormatter::new();
                formatter.options_mut().set_rip_relative_addresses(true);
                formatter
                    .options_mut()
                    .set_gas_show_mnemonic_size_suffix(true);
                formatter.format(&instruction, &mut text);
            }
        }
    }
    text
}

fn check(is_intel: bool) {
    let mut problems = Vec::new();
    let mut count = 0;
    for code in Code::values() {
        for in_memory in [false, true] {
            let Some(bytes) = example(code, in_memory) else {
                continue;
            };
            let mut wanted = text(&bytes, is_intel);
            // Names that no assembler has, prefixes on their own, and other names for the same.
            let is_strange = [
                "prefetch_",
                "data16 ",
                "data64 ",
                "sal",
                "rex.w ",
                "pcmpestr",
                "vpcmpestr",
                "(bad)",
            ];
            let is_strange = is_strange.iter().any(|start| wanted.starts_with(start));
            let has_strange_size = wanted.contains("fpu")
                || wanted.contains("mem384")
                || wanted.contains("fwait; ")
                || !is_intel
                    && ["env", "rstor", "save"]
                        .iter()
                        .any(|name| wanted.contains(name));
            // These use the lower half of an address, which nobody writes.
            let is_half = ["(eax", " eax", "(%eax", " %eax"]
                .iter()
                .any(|text| wanted.contains(text))
                && code.op_code().op_count() == 0;
            // `iret` with 16 bits has the same name as the usual one.
            let is_16 = matches!(code, Code::Iretw | Code::Pushfw | Code::Popfw);
            if is_strange || has_strange_size || is_half || is_intel && is_16 {
                continue;
            }
            if is_intel && code.op_code().require_op_mask_register() {
                wanted = wanted.replace(",k3", " {k3}");
            }
            let start = if is_intel {
                ".intel_syntax noprefix\n"
            } else {
                ""
            };
            count += 1;
            match assembled(&format!("{start}{wanted}\n")) {
                Ok(found) if found == bytes || text(&found, is_intel) == text(&bytes, is_intel) => {
                }
                Ok(found) => problems.push(format!(
                    "{code:?}: '{wanted}' became '{}' {found:x?}",
                    text(&found, is_intel)
                )),
                Err(error) => problems.push(format!("{code:?}: '{wanted}': {error}")),
            }
        }
    }
    assert!(count > 5000, "only {count} forms");
    println!("{count} forms, {} problems", problems.len());
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn syntax_of_intel() {
    check(true);
}

#[test]
fn syntax_of_at_and_t() {
    check(false);
}
