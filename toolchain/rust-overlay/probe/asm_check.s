# Functions for `asm_check.rs`, in the syntax that compilers of C write.
    .text
    .globl  sum_of
    .type   sum_of, @function
sum_of:                         # (numbers, count)
    .cfi_startproc
    xorl    %eax, %eax
    testq   %rsi, %rsi
    je      .Lend
.Lnext:
    addq    (%rdi), %rax
    addq    $8, %rdi
    decq    %rsi
    jne     .Lnext
.Lend:
    ret
    .cfi_endproc
    .size   sum_of, .-sum_of

    .section .rodata.str1.1, "aMS", @progbits, 1
.Lgreeting:
    .string "from as"
    .section .data.rel.ro, "aw", @progbits
    .globl  greeting
    .balign 8
    .type   greeting, @object
greeting:
    .quad   .Lgreeting
    .size   greeting, 8
