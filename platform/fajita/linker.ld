/* Linked at 0 and relocated by the entry code to wherever ABL loads it. */
ENTRY(_start)

SECTIONS
{
    . = 0;
    __image_start = .;
    .text : { KEEP(*(.text.boot)) *(.text .text.*) }
    .rodata : ALIGN(8) { *(.rodata .rodata.*) }
    .data.rel.ro : ALIGN(8) { *(.data.rel.ro .data.rel.ro.*) }
    .data : ALIGN(8) { *(.data .data.*) *(.got .got.*) }
    .rela.dyn : ALIGN(8) { __rela_start = .; KEEP(*(.rela.dyn)) __rela_end = .; }
    .bss (NOLOAD) : ALIGN(64) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(64);
        __bss_end = .;
    }
    /* One of each per core; the sizes are also in entry.S and cores.rs. */
    .stacks (NOLOAD) : ALIGN(4096) {
        __stacks = .;
        . += 0x40000 * 8;
        __fault_stacks = .;
        . += 0x4000 * 8;
    }
    __image_end = .;
    /* A difference, so that it is a number and not an address to relocate. */
    __image_size = __image_end - __image_start;

    /DISCARD/ : {
        *(.comment) *(.note*) *(.eh_frame*) *(.interp) *(.hash) *(.gnu.hash)
        *(.dynsym) *(.dynstr) *(.dynamic) *(.plt) *(.rela.plt)
    }
}
