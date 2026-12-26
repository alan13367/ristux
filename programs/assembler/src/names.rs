//! The names of registers and instructions.

use std::{collections::HashMap, sync::OnceLock};

use iced_x86::{Code, EncodingKind, OpCodeOperandKind as Kind, Register};

pub fn register(name: &str) -> Option<Register> {
    static REGISTERS: OnceLock<HashMap<String, Register>> = OnceLock::new();
    let registers = REGISTERS.get_or_init(|| {
        let mut all: HashMap<_, _> = Register::values()
            .filter(|register| *register != Register::None && !register.is_st())
            .map(|register| (format!("{register:?}").to_ascii_lowercase(), register))
            .collect();
        for number in 8..16 {
            all.insert(format!("r{number}b"), Register::R8L + (number - 8));
        }
        all
    });
    registers.get(name).copied()
}

/// All forms of the instructions with a name, in 64-bit mode.
pub fn forms(name: &str) -> &'static [Code] {
    static FORMS: OnceLock<HashMap<String, Vec<Code>>> = OnceLock::new();
    let forms = FORMS.get_or_init(|| {
        let mut forms = HashMap::<_, Vec<_>>::new();
        for code in Code::values() {
            let about = code.op_code();
            let is_other = about.op_kinds().iter().any(|kind| {
                // Jumps with 16 bits, and those of processors that were never sold.
                matches!(
                    kind,
                    Kind::br16_1 | Kind::br16_2 | Kind::xbegin_2 | Kind::brdisp_2 | Kind::brdisp_4
                )
            });
            // The names of these are the same as those of others, or nobody uses them.
            let is_other =
                is_other || about.is_reserved_nop() || format!("{code:?}").starts_with("VEX_KNC");
            if about.is_instruction()
                && about.mode64()
                && about.encoding() != EncodingKind::MVEX
                && !is_other
            {
                let name = format!("{:?}", code.mnemonic()).to_ascii_lowercase();
                forms.entry(name).or_default().push(code);
            }
        }
        forms
    });
    forms.get(name).map_or(&[], Vec::as_slice)
}

pub fn is_jump(name: &str) -> bool {
    forms(name).iter().any(|code| {
        let kinds = code.op_code().op_kinds();
        kinds
            .iter()
            .any(|kind| matches!(kind, Kind::br64_1 | Kind::br64_4 | Kind::xbegin_4))
    })
}

const CONDITIONS: [(&str, &str); 14] = [
    ("z", "e"),
    ("nz", "ne"),
    ("c", "b"),
    ("nae", "b"),
    ("nc", "ae"),
    ("nb", "ae"),
    ("na", "be"),
    ("nbe", "a"),
    ("nge", "l"),
    ("nl", "ge"),
    ("ng", "le"),
    ("nle", "g"),
    ("pe", "p"),
    ("po", "np"),
];
/// How two numbers are compared by `cmpps` and those like it.
const COMPARISONS: [&str; 32] = [
    "eq", "lt", "le", "unord", "neq", "nlt", "nle", "ord", "eq_uq", "nge", "ngt", "false",
    "neq_oq", "ge", "gt", "true", "eq_os", "lt_oq", "le_oq", "unord_s", "neq_us", "nlt_uq",
    "nle_uq", "ord_s", "eq_us", "nge_uq", "ngt_uq", "false_os", "neq_os", "ge_oq", "gt_oq",
    "true_us",
];

/// The usual name for an instruction with several, and a last operand that is part of the name.
pub fn usual(name: &str) -> (String, Option<u8>) {
    let simple = match name {
        "sal" => "shl",
        "loopz" => "loope",
        "loopnz" => "loopne",
        "fwait" => "wait",
        "xlat" => "xlatb",
        "pushf" => "pushfq",
        "popf" => "popfq",
        "iret" => "iretd",
        // Those with 16 bits, whose name others use for 64.
        "pushfw" => "pushf",
        "popfw" => "popf",
        "iretw" => "iret",
        "retn" => "ret",
        "lret" => "retf",
        "ud2a" => "ud2",
        "ud2b" => "ud1",
        "icebp" => "int1",
        _ => "",
    };
    if !simple.is_empty() {
        return (simple.into(), None);
    }
    for start in ["j", "set", "cmov"] {
        let condition = name.strip_prefix(start);
        let usual = CONDITIONS
            .iter()
            .find(|(other, _)| Some(*other) == condition);
        if let Some((_, usual)) = usual {
            return (format!("{start}{usual}"), None);
        }
    }
    if let Some(condition) = (name.strip_prefix("cmp")).and_then(|rest| rest.strip_suffix("xadd")) {
        let usual = CONDITIONS.iter().find(|(other, _)| *other == condition);
        let condition = match usual.map_or(condition, |(_, usual)| usual) {
            "e" => "z",
            "ne" => "nz",
            "ae" => "nb",
            "a" => "nbe",
            "ge" => "nl",
            "g" => "nle",
            other => other,
        };
        return (format!("cmp{condition}xadd"), None);
    }
    for start in ["pclmul", "vpclmul"] {
        for (index, parts) in ["lqlq", "hqlq", "lqhq", "hqhq"].iter().enumerate() {
            if name
                .strip_prefix(start)
                .and_then(|rest| rest.strip_suffix("dq"))
                == Some(*parts)
            {
                let halves = [0x00, 0x01, 0x10, 0x11][index];
                return (format!("{start}qdq"), Some(halves));
            }
        }
    }
    for start in ["vcmp", "cmp"] {
        for kind in ["ps", "pd", "ss", "sd", "ph", "sh"] {
            let comparison = (name.strip_prefix(start)).and_then(|rest| rest.strip_suffix(kind));
            // The old instructions have only the first eight.
            let count = if start == "cmp" { 8 } else { 32 };
            let known = COMPARISONS[..count]
                .iter()
                .position(|known| Some(*known) == comparison);
            if let Some(number) = known {
                return (format!("{start}{kind}"), Some(number as u8));
            }
        }
    }
    if let Some(rest) = name.strip_prefix("vpcmp") {
        for kind in ["ub", "uw", "ud", "uq", "b", "w", "d", "q"] {
            let number = match rest.strip_suffix(kind) {
                Some("eq") if kind.starts_with('u') => 0,
                Some("lt") => 1,
                Some("le") => 2,
                Some("neq" | "ne") => 4,
                Some("nlt" | "ge") => 5,
                Some("nle") => 6,
                Some("gt") if kind.starts_with('u') => 6,
                _ => continue,
            };
            return (format!("vpcmp{kind}"), Some(number));
        }
    }
    (name.into(), None)
}
