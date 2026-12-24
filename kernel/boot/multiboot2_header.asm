.section .multiboot2_header, "a"
.align 8

.set MULTIBOOT2_MAGIC, 0xe85250d6
.set MULTIBOOT2_ARCHITECTURE_I386, 0
.set MULTIBOOT2_HEADER_LENGTH, multiboot2_header_end - multiboot2_header
.set MULTIBOOT2_CHECKSUM, -(MULTIBOOT2_MAGIC + MULTIBOOT2_ARCHITECTURE_I386 + MULTIBOOT2_HEADER_LENGTH)

multiboot2_header:
    .long MULTIBOOT2_MAGIC
    .long MULTIBOOT2_ARCHITECTURE_I386
    .long MULTIBOOT2_HEADER_LENGTH
    .long MULTIBOOT2_CHECKSUM

    // Text mode works, but the mode that the screen prefers is better. Both tags are optional.
    // GRUB sets `gfxpayload` when it reads this, so its configuration can only choose another
    // mode after the line with `multiboot2`.
    .align 8
    .short 4
    .short 1
    .long 12
    .long 2

    .align 8
    .short 5
    .short 1
    .long 20
    .long 0
    .long 0
    .long 0

    .align 8
    .short 0
    .short 0
    .long 8
multiboot2_header_end:

// Other assembly can follow in the same object, and must not end up in this section.
.text
