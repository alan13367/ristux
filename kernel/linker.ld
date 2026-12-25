ENTRY(_start)
OUTPUT_FORMAT(elf64-x86-64)

KERNEL_LOAD_ADDR = 1M;

SECTIONS
{
    . = KERNEL_LOAD_ADDR;

    .boot ALIGN(8) :
    {
        KEEP(*(.multiboot2_header))
        *(.text.boot)
        *(.rodata.boot)
        KEEP(*(.ap_trampoline))
    }

    .bss.boot ALIGN(4K) :
    {
        *(.bss.boot)
    }

    /* Transition VMA to higher-half, keeping LMA contiguous */
    . = . + 0xffffffff80000000;
    __kernel_start = .;

    .text ALIGN(4K) : AT(ADDR(.text) - 0xffffffff80000000)
    {
        *(.text .text.*)
    }

    .rodata ALIGN(4K) : AT(ADDR(.rodata) - 0xffffffff80000000)
    {
        *(.rodata .rodata.*)
    }

    .data ALIGN(4K) : AT(ADDR(.data) - 0xffffffff80000000)
    {
        *(.data .data.*)
        *(.got .got.*)
    }

    .bss ALIGN(64K) : AT(ADDR(.bss) - 0xffffffff80000000)
    {
        *(COMMON)
        *(.bss .bss.*)
    }

    __kernel_end = .;

    /* The low addresses go away once programs run, so only the boot code can be there. */
    ASSERT(page_fault_stub > __kernel_start, "interrupt handlers are at a low address")
    ASSERT(switch_stacks > __kernel_start, "switch_stacks is at a low address")
    ASSERT(uaccess_copy > __kernel_start, "uaccess_copy is at a low address")

    /DISCARD/ :
    {
        *(.eh_frame_hdr)
        *(.eh_frame .eh_frame.*)
        *(.note .note.*)
        *(.comment)
    }
}
