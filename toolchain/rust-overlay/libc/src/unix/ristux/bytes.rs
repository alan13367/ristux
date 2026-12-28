//! Copying, filling, and comparing memory. The kernel uses this file as well, and
//! `probe/bytes_check.rs` tests it in both.
//!
//! Those of `compiler_builtins` start three instructions with `rep` each time, and each of them needs
//! some 10 ns before it does something. Most of what is copied is shorter than 100 bytes, so
//! here only long pieces are for `rep`. No vectors, because the kernel does not save them.
//!
//! What is at the end is moved together with what is ahead of it, without counting single bytes.

core::arch::global_asm!(
    r#"
.pushsection .text.bytes, "ax", @progbits

# (target, source, length) -> target
.globl memcpy
.type memcpy, @function
.balign 32
memcpy:
    mov rax, rdi
    cmp rdx, 32
    ja 30f
# Reads everything before it writes, so memmove needs this as well.
.Lshort_copy:
    cmp edx, 16
    jb 10f
    mov rcx, [rsi]
    mov r8, [rsi + 8]
    mov r9, [rsi + rdx - 16]
    mov r10, [rsi + rdx - 8]
    mov [rdi], rcx
    mov [rdi + 8], r8
    mov [rdi + rdx - 16], r9
    mov [rdi + rdx - 8], r10
    ret
10: cmp edx, 8
    jb 11f
    mov rcx, [rsi]
    mov r8, [rsi + rdx - 8]
    mov [rdi], rcx
    mov [rdi + rdx - 8], r8
    ret
11: cmp edx, 4
    jb 12f
    mov ecx, [rsi]
    mov r8d, [rsi + rdx - 4]
    mov [rdi], ecx
    mov [rdi + rdx - 4], r8d
    ret
12: test edx, edx
    je 13f
    mov r9d, edx
    shr r9d, 1
    movzx ecx, byte ptr [rsi]
    movzx r8d, byte ptr [rsi + r9]
    movzx r10d, byte ptr [rsi + rdx - 1]
    mov [rdi], cl
    mov [rdi + r9], r8b
    mov [rdi + rdx - 1], r10b
13: ret
.balign 16
30: cmp rdx, {LONG}
    jae 40f
31: mov rcx, [rsi]
    mov r8, [rsi + 8]
    mov r9, [rsi + 16]
    mov r10, [rsi + 24]
    mov [rdi], rcx
    mov [rdi + 8], r8
    mov [rdi + 16], r9
    mov [rdi + 24], r10
    add rsi, 32
    add rdi, 32
    sub rdx, 32
    cmp rdx, 32
    ja 31b
    mov rcx, [rsi + rdx - 32]
    mov r8, [rsi + rdx - 24]
    mov r9, [rsi + rdx - 16]
    mov r10, [rsi + rdx - 8]
    mov [rdi + rdx - 32], rcx
    mov [rdi + rdx - 24], r8
    mov [rdi + rdx - 16], r9
    mov [rdi + rdx - 8], r10
    ret
40: mov r8, [rsi + rdx - 8]
    lea r9, [rdi + rdx - 8]
    mov rcx, rdx
    shr rcx, 3
    rep movsq
    mov [r9], r8
    ret
.size memcpy, . - memcpy

# (target, source, length) -> target, where both can overlap
.globl memmove
.type memmove, @function
.balign 32
memmove:
    mov rax, rdi
    cmp rdx, 32
    jbe .Lshort_copy
    mov rcx, rdi
    sub rcx, rsi
    cmp rcx, rdx
    jb 20f
    neg rcx
    cmp rcx, rdx
    jae 30b
# The target is ahead of the source: forwards. The end is read before something is written there.
    mov r8, [rsi + rdx - 8]
    lea r9, [rdi + rdx - 8]
10: mov rcx, [rsi]
    mov r10, [rsi + 8]
    mov [rdi], rcx
    mov [rdi + 8], r10
    add rsi, 16
    add rdi, 16
    sub rdx, 16
    cmp rdx, 16
    jae 10b
    cmp edx, 8
    jb 11f
    mov rcx, [rsi]
    mov [rdi], rcx
11: mov [r9], r8
    ret
# The target is behind the source: backwards, and the same with the beginning.
20: mov r8, [rsi]
21: mov rcx, [rsi + rdx - 8]
    mov r10, [rsi + rdx - 16]
    mov [rdi + rdx - 8], rcx
    mov [rdi + rdx - 16], r10
    sub rdx, 16
    cmp rdx, 16
    jae 21b
    cmp edx, 8
    jb 22f
    mov rcx, [rsi + rdx - 8]
    mov [rdi + rdx - 8], rcx
22: mov [rdi], r8
    ret
.size memmove, . - memmove

# (target, byte, length) -> target
.globl memset
.type memset, @function
.balign 32
memset:
    mov rax, rdi
    movzx esi, sil
    movabs rcx, 0x0101010101010101
    imul rsi, rcx
    cmp rdx, 16
    jb 20f
    lea r8, [rdi + rdx - 16]
    cmp rdx, {LONG}
    jae 30f
10: mov [rdi], rsi
    mov [rdi + 8], rsi
    add rdi, 16
    cmp rdi, r8
    jb 10b
    mov [r8], rsi
    mov [r8 + 8], rsi
    ret
20: cmp edx, 8
    jb 21f
    mov [rdi], rsi
    mov [rdi + rdx - 8], rsi
    ret
21: cmp edx, 4
    jb 22f
    mov [rdi], esi
    mov [rdi + rdx - 4], esi
    ret
22: test edx, edx
    je 23f
    mov [rdi], sil
    mov [rdi + rdx - 1], sil
    shr edx, 1
    mov [rdi + rdx], sil
23: ret
30: mov r9, rax
    mov rax, rsi
    mov rcx, rdx
    shr rcx, 3
    rep stosq
    mov [r8 + 8], rsi
    mov rax, r9
    ret
.size memset, . - memset

# (one, other, length) -> less than 0, 0, or more
.globl memcmp
.type memcmp, @function
.globl bcmp
.type bcmp, @function
.balign 32
memcmp:
bcmp:
    cmp rdx, 8
    jb 20f
    sub rdx, 8
    xor ecx, ecx
    jmp 11f
10: mov rax, [rdi + rcx]
    mov r8, [rsi + rcx]
    add rcx, 8
    cmp rax, r8
    jne 12f
11: cmp rcx, rdx
    jb 10b
    mov rax, [rdi + rdx]
    mov r8, [rsi + rdx]
    cmp rax, r8
    jne 12f
    xor eax, eax
    ret
# The first byte that differs decides, and is the most important one after turning them around.
12: bswap rax
    bswap r8
    cmp rax, r8
    sbb eax, eax
    or eax, 1
    ret
20: xor ecx, ecx
    xor eax, eax
21: cmp rcx, rdx
    je 22f
    movzx eax, byte ptr [rdi + rcx]
    movzx r8d, byte ptr [rsi + rcx]
    inc rcx
    sub eax, r8d
    je 21b
22: ret
.size memcmp, . - memcmp
.size bcmp, . - bcmp

.popsection
"#,
    LONG = const 2048,
);
