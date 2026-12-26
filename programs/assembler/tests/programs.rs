//! Whole programs: labels, jumps, sections, macros, and mistakes.

fn number(bytes: &[u8], at: usize, size: usize) -> usize {
    let mut number = [0; 8];
    number[..size].copy_from_slice(&bytes[at..at + size]);
    usize::from_le_bytes(number)
}

/// The kind, the first number, and the contents of each section.
fn sections(object: &[u8]) -> Vec<(usize, usize, &[u8])> {
    let start = number(object, 40, 8);
    let count = number(object, 60, 2);
    let header = |index| start + index * 64;
    (0..count)
        .map(|index| {
            let at = number(object, header(index) + 24, 8);
            let size = number(object, header(index) + 32, 8);
            let kind = number(object, header(index) + 4, 4);
            let contents = if kind == 8 {
                &[][..]
            } else {
                &object[at..at + size]
            };
            (kind, number(object, header(index) + 44, 4), contents)
        })
        .collect()
}

fn assemble(source: &str) -> Vec<u8> {
    ristux_assembler::assemble(source).unwrap_or_else(|errors| panic!("{errors:?}\n{source}"))
}

/// What is in `.text`, without what the linker has to add.
#[track_caller]
fn is(source: &str, bytes: &[u8]) {
    let object = assemble(source);
    assert_eq!(sections(&object)[1].2, bytes, "{source}");
}

#[track_caller]
fn is_intel(source: &str, bytes: &[u8]) {
    is(&format!(".intel_syntax noprefix\n{source}"), bytes);
}

/// The places, kinds, and distances that are left to the linker in `.text`.
fn left(source: &str) -> Vec<(usize, usize, i64)> {
    let object = assemble(source);
    let sections = sections(&object);
    let found = sections
        .iter()
        .find(|(kind, about, _)| *kind == 4 && *about == 1);
    found.map_or(Vec::new(), |(_, _, contents)| {
        contents
            .chunks(24)
            .map(|entry| {
                (
                    number(entry, 0, 8),
                    number(entry, 8, 4),
                    number(entry, 16, 8) as i64,
                )
            })
            .collect()
    })
}

#[track_caller]
fn fails(source: &str, line: usize, message: &str) {
    let errors = ristux_assembler::assemble(source).expect_err(source);
    assert_eq!(
        (errors[0].line, &*errors[0].message),
        (line, message),
        "{source}"
    );
}

#[test]
fn jumps_are_as_short_as_possible() {
    is("1: nop\njmp 1b\njmp 2f\n2:", &[0x90, 0xeb, 0xfd, 0xeb, 0]);
    let mut far = vec![0xe9, 0x80, 0, 0, 0];
    far.extend([0; 128]);
    is("jmp end\n.zero 128\nend:", &far);
    let mut near = vec![0xeb, 127];
    near.extend([0; 127]);
    is("jmp end\n.zero 127\nend:", &near);
    // Others can replace what is global, so that only the linker knows where it is.
    assert_eq!(left(".globl f\nf: jmp f\ncall g"), [(1, 4, -4), (6, 4, -4)]);
    is("jrcxz 1f\n1: loop 1b", &[0xe3, 0, 0xe2, 0xfe]);
}

#[test]
fn addresses_with_symbols() {
    let intel = ".intel_syntax noprefix\n";
    let left_by = |line: &str| left(&format!("{intel}{line}"));
    assert_eq!(left_by("mov rax, [rip + a]"), [(3, 2, -4)]);
    // What comes after the address counts, too.
    assert_eq!(left_by("mov dword ptr [rip + a + 8], 5"), [(2, 2, 0)]);
    assert_eq!(left_by("call [rip + a@GOTPCREL]"), [(2, 9, -4)]);
    assert_eq!(left_by("mov eax, offset a"), [(1, 10, 0)]);
    assert_eq!(left_by("mov rax, offset a"), [(3, 11, 0)]);
    assert_eq!(left_by("movabs rax, offset a"), [(2, 1, 0)]);
    assert_eq!(left_by("mov eax, a[rcx*4]"), [(3, 11, 0)]);
    assert_eq!(left_by("mov eax, fs:a@TPOFF"), [(4, 23, 0)]);
    assert_eq!(left(".quad a, a-., 1"), [(0, 1, 0), (8, 24, 0)]);
    assert_eq!(left("lea a(%rip), %rax"), [(3, 2, -4)]);
    is("lea 1f(%rip), %rax\n1:", &[0x48, 0x8d, 0x05, 0, 0, 0, 0]);
    is_intel("lea rax, [rip + 5]", &[0x48, 0x8d, 0x05, 5, 0, 0, 0]);
}

#[test]
fn numbers_and_sizes() {
    is_intel("add rax, 0xffffffffffffffff", &[0x48, 0x83, 0xc0, 0xff]);
    is_intel("mov rax, -1", &[0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff]);
    is_intel(
        "mov rax, 0x80000000",
        &[0x48, 0xb8, 0, 0, 0, 0x80, 0, 0, 0, 0],
    );
    is_intel("mov al, 'a'", &[0xb0, 0x61]);
    is_intel("push 5\npush 500", &[0x6a, 5, 0x68, 0xf4, 1, 0, 0]);
    is_intel(
        "mov byte ptr [rsp + 8*2 - 1], 1",
        &[0xc6, 0x44, 0x24, 0x0f, 1],
    );
    is_intel("mov eax, [2*rax + rbx + (1 shl 3)]", &[0x8b, 0x44, 0x43, 8]);
    is_intel("mov al, 1 | 2 << 2", &[0xb0, 9]);
    // The assembler of GNU has other rules outside of these operands.
    is(
        ".byte 1 | 2 + 4, -7/2, 0b101, 017, 0x1F",
        &[7, 0xfd, 5, 15, 31],
    );
    is("shl %eax\nimul $3, %eax", &[0xd1, 0xe0, 0x6b, 0xc0, 3]);
    is("lock\naddl $1, (%rdi)", &[0xf0, 0x83, 0x07, 1]);
    is("fsubp %st, %st(1)", &[0xde, 0xe1]);
}

#[test]
fn data_and_alignment() {
    is(
        ".ascii \"a;#\\n\\x41\\101\"; .asciz \"b\" # rest",
        b"a;#\nAAb\0",
    );
    is(
        "ret\n.p2align 2\nret\n.balign 4, 0xcc",
        &[0xc3, 0x0f, 0x1f, 0, 0xc3, 0xcc, 0xcc, 0xcc],
    );
    is(
        "ret\n.p2align 4,,3\nret /* \n */ ; ret // x",
        &[0xc3, 0xc3, 0xc3],
    );
    is(
        "nop\n.org 4, 1\n.fill 2, 2, 3",
        &[0x90, 1, 1, 1, 3, 0, 3, 0],
    );
    is(
        ".set n, 3\nn2 = n * 2\n.byte n2, 2f - 1f\n1: .short 1\n2:",
        &[6, 2, 1, 0],
    );
    let object = assemble(".bss\n.zero 100\n.section .rodata.x,\"a\",@progbits\n.byte 9");
    let sections = sections(&object);
    assert_eq!(
        (sections[2].0, sections[3].0, sections[3].2),
        (8, 1, &[9][..])
    );
}

#[test]
fn macros_and_conditions() {
    is(
        ".macro both a, b=2, rest:vararg\n.byte \\a, \\b\n.ifnb \\rest\n.byte \\rest\n.endif\n.endm\n\
         both 1\nboth 3 4\nboth 5, 6, 7, 8\nboth b=1, a=9",
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 1],
    );
    is(
        ".irp r, 1, 2\n.rept 2\n.byte \\r\n.endr\n.endr",
        &[1, 1, 2, 2],
    );
    is(".macro m\nl\\@: .byte \\@\n.endm\nm\nm", &[1, 2]);
    is(
        ".set x, 2\n.if x == 1\n.byte 1\n.elseif x == 2\n.byte 2\n.else\n.byte 3\n.endif",
        &[2],
    );
    is(".ifdef y\n.if 1/0\n.endif\n.else\nnop\n.endif", &[0x90]);
}

#[test]
fn mistakes_say_what_is_wrong() {
    fails("nop\nmove %eax, %ebx", 2, "there is no instruction 'move'");
    fails(
        "mov %eax, %rbx",
        1,
        "'mov' does not exist with these operands",
    );
    let intel = ".intel_syntax noprefix\n";
    fails(
        &format!("{intel}mov [rax], 1"),
        2,
        "the size of the place in memory is not known",
    );
    fails(
        &format!("{intel}mov rax, [rax+rbx*3]"),
        2,
        "a register can be multiplied by 1, 2, 4, or 8 here",
    );
    fails("mov %foo, %eax", 1, "there is no register 'foo'");
    fails("a:\na:", 2, "'a' exists already");
    fails("jmp 1b", 1, "there is no label 1 before this");
    fails(".byte 300", 1, "300 does not fit into 1 bytes");
    fails(".strange 1", 1, "'.strange' is not supported");
    fails(".if 1", 0, ".endif is missing");
    fails(".macro m\nm\n.endm\nm", 4, "the program does not end");
    fails(
        ".globl f\nadd $f - g, %eax",
        0,
        "the distance between these places is not known",
    );
}
