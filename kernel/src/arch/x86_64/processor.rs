//! What the processor says about itself, in the words of Linux.

use alloc::string::String;
use core::arch::x86_64::{__cpuid, __cpuid_count, CpuidResult};

pub struct Processor {
    pub vendor: String,
    pub name: String,
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    pub highest_leaf: u32,
    pub features: String,
    pub cache_line: u32,
    pub physical_bits: u32,
    pub virtual_bits: u32,
}

/// Names of bits, from the lowest on. Empty ones have no name.
type Names = [&'static str; 32];

const BASIC_EDX: Names = [
    "fpu", "vme", "de", "pse", "tsc", "msr", "pae", "mce", "cx8", "apic", "", "sep", "mtrr", "pge",
    "mca", "cmov", "pat", "pse36", "pn", "clflush", "", "dts", "acpi", "mmx", "fxsr", "sse",
    "sse2", "ss", "ht", "tm", "ia64", "pbe",
];
const BASIC_ECX: Names = [
    "pni",
    "pclmulqdq",
    "dtes64",
    "monitor",
    "ds_cpl",
    "vmx",
    "smx",
    "est",
    "tm2",
    "ssse3",
    "cid",
    "sdbg",
    "fma",
    "cx16",
    "xtpr",
    "pdcm",
    "",
    "pcid",
    "dca",
    "sse4_1",
    "sse4_2",
    "x2apic",
    "movbe",
    "popcnt",
    "tsc_deadline_timer",
    "aes",
    "xsave",
    "",
    "avx",
    "f16c",
    "rdrand",
    "hypervisor",
];
const EXTENDED_EDX: Names = [
    "", "", "", "", "", "", "", "", "", "", "", "syscall", "", "", "", "", "", "", "", "mp", "nx",
    "", "mmxext", "", "", "fxsr_opt", "pdpe1gb", "rdtscp", "", "lm", "3dnowext", "3dnow",
];
const EXTENDED_ECX: Names = [
    "lahf_lm",
    "cmp_legacy",
    "svm",
    "extapic",
    "cr8_legacy",
    "abm",
    "sse4a",
    "misalignsse",
    "3dnowprefetch",
    "osvw",
    "ibs",
    "xop",
    "skinit",
    "wdt",
    "",
    "lwp",
    "fma4",
    "tce",
    "",
    "nodeid_msr",
    "",
    "tbm",
    "topoext",
    "perfctr_core",
    "perfctr_nb",
    "",
    "bpext",
    "ptsc",
    "perfctr_llc",
    "mwaitx",
    "",
    "",
];
const STRUCTURED_EBX: Names = [
    "fsgsbase",
    "tsc_adjust",
    "sgx",
    "bmi1",
    "hle",
    "avx2",
    "",
    "smep",
    "bmi2",
    "erms",
    "invpcid",
    "rtm",
    "cqm",
    "",
    "mpx",
    "rdt_a",
    "avx512f",
    "avx512dq",
    "rdseed",
    "adx",
    "smap",
    "avx512ifma",
    "",
    "clflushopt",
    "clwb",
    "intel_pt",
    "avx512pf",
    "avx512er",
    "avx512cd",
    "sha_ni",
    "avx512bw",
    "avx512vl",
];
const STRUCTURED_ECX: Names = [
    "",
    "avx512vbmi",
    "umip",
    "pku",
    "ospke",
    "waitpkg",
    "avx512_vbmi2",
    "",
    "gfni",
    "vaes",
    "vpclmulqdq",
    "avx512_vnni",
    "avx512_bitalg",
    "tme",
    "avx512_vpopcntdq",
    "",
    "la57",
    "",
    "",
    "",
    "",
    "",
    "rdpid",
    "",
    "",
    "cldemote",
    "",
    "movdiri",
    "movdir64b",
    "",
    "",
    "",
];

pub fn describe() -> Processor {
    let highest = __cpuid(0);
    let basic = __cpuid(1);
    let highest_extended = __cpuid(0x8000_0000).eax;
    let extended = |leaf| {
        if leaf <= highest_extended {
            __cpuid(leaf)
        } else {
            CpuidResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            }
        }
    };
    let mut family = basic.eax >> 8 & 0xf;
    let mut model = basic.eax >> 4 & 0xf;
    if family == 0xf || family == 6 {
        model |= (basic.eax >> 16 & 0xf) << 4;
    }
    if family == 0xf {
        family += basic.eax >> 20 & 0xff;
    }
    let mut features = String::new();
    let mut add = |names: &Names, bits: u32| {
        for (bit, name) in names.iter().enumerate() {
            if !name.is_empty() && bits >> bit & 1 != 0 {
                if !features.is_empty() {
                    features.push(' ');
                }
                features.push_str(name);
            }
        }
    };
    add(&BASIC_EDX, basic.edx);
    let more = extended(0x8000_0001);
    add(&EXTENDED_EDX, more.edx);
    add(&BASIC_ECX, basic.ecx);
    add(&EXTENDED_ECX, more.ecx);
    if highest.eax >= 7 {
        let structured = __cpuid_count(7, 0);
        add(&STRUCTURED_EBX, structured.ebx);
        add(&STRUCTURED_ECX, structured.ecx);
    }
    let sizes = extended(0x8000_0008).eax;
    Processor {
        vendor: text(&[highest.ebx, highest.edx, highest.ecx]),
        name: text(
            &[0x8000_0002, 0x8000_0003, 0x8000_0004]
                .map(extended)
                .map(|part| [part.eax, part.ebx, part.ecx, part.edx])
                .concat(),
        ),
        family,
        model,
        stepping: basic.eax & 0xf,
        highest_leaf: highest.eax,
        features,
        cache_line: (basic.ebx >> 8 & 0xff) * 8,
        physical_bits: if sizes == 0 { 36 } else { sizes & 0xff },
        virtual_bits: if sizes == 0 { 48 } else { sizes >> 8 & 0xff },
    }
}

/// The letters in some registers, up to the first zero.
fn text(registers: &[u32]) -> String {
    let letters = registers.iter().flat_map(|register| register.to_le_bytes());
    let text: String = letters
        .take_while(|letter| *letter != 0)
        .map(char::from)
        .collect();
    String::from(text.trim())
}
