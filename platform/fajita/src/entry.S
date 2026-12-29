// Entry from ABL: x0 = device tree, MMU off, interrupts masked, EL1 (the
// Qualcomm hypervisor keeps EL2).
// EL2 -> EL1 if the bootloader or the firmware starts us there.
.macro leave_el2 next
    mrs x0, CurrentEL
    cmp x0, #(2 << 2)
    b.ne \next
    mov x0, #0x80000000         // HCR_EL2.RW: EL1 is AArch64
    msr hcr_el2, x0
    msr cptr_el2, xzr
    mov x0, #3
    msr cnthctl_el2, x0
    msr cntvoff_el2, xzr
    movz x0, #0x30d0, lsl #16   // SCTLR_EL1 reset value: MMU and caches off
    movk x0, #0x0800
    msr sctlr_el1, x0
    mov x0, #0x3c5
    msr spsr_el2, x0
    adr x0, \next
    msr elr_el2, x0
    isb
    eret
.endm

.macro enter_el1
    mov x0, #0x300000           // no FP/SIMD traps
    msr cpacr_el1, x0
    adrp x0, vectors
    add x0, x0, :lo12:vectors
    msr vbar_el1, x0
    isb
    msr fpcr, xzr
    msr fpsr, xzr
.endm

// sp = the top of core x0's stack.
.macro core_stack
    adrp x1, __stacks
    add x1, x1, :lo12:__stacks
    add x0, x0, #1
    add x0, x1, x0, lsl #18
    mov sp, x0
.endm

.section .text.boot, "ax"
.global _start
_start:
    b 1f                        // the 64-byte arm64 Image header
    .word 0
    .quad 0x80000               // text_offset
    .quad __image_size
    .quad 0, 0, 0, 0
    .ascii "ARM\x64"
    .word 0
1:
    msr daifset, #0xf
    mov x19, x0
    mrs x20, CurrentEL
    ubfx x20, x20, #2, #2
    leave_el2 2f
2:
    mrs x21, sctlr_el1
    enter_el1

    // Drop what the caches still hold of the whole image, .bss and stacks.
    // Everything below is written past the caches; an old line would hide it
    // once they are on, or be written back over it.
    adr x0, _start
    adrp x1, __image_end
    add x1, x1, :lo12:__image_end
3:  dc civac, x0
    add x0, x0, #64
    cmp x0, x1
    b.lo 3b
    dsb sy
    adrp x0, __bss_start
    add x0, x0, :lo12:__bss_start
    adrp x1, __bss_end
    add x1, x1, :lo12:__bss_end
4:  stp xzr, xzr, [x0], #16
    cmp x0, x1
    b.lo 4b

    // Relocate: linked at 0, so the load address is the offset.
    adr x2, _start
    adrp x3, __rela_start
    add x3, x3, :lo12:__rela_start
    adrp x4, __rela_end
    add x4, x4, :lo12:__rela_end
5:  cmp x3, x4
    b.hs 6f
    ldp x5, x6, [x3]
    ldr x7, [x3, #16]
    add x3, x3, #24
    cmp w6, #1027               // R_AARCH64_RELATIVE
    b.ne 5b
    add x7, x7, x2
    str x7, [x5, x2]
    b 5b
6:
    dsb sy
    mov x0, #0
    core_stack
    mov x0, x19
    mov x1, x20
    mov x2, x21
    bl kernel_main
7:  wfe
    b 7b

// Another core, started by PSCI CPU_ON with its number in x0 and the MMU off.
.global secondary_entry
secondary_entry:
    msr daifset, #0xf
    mov x19, x0
    leave_el2 1f
1:
    enter_el1
    mov x0, x19
    core_stack
    // Core 0's memory map. Shared data and atomics need it, so first of all.
    adrp x3, BMLLM_SECONDARY_MMU
    add x3, x3, :lo12:BMLLM_SECONDARY_MMU
    ldp x4, x5, [x3]
    ldp x6, x7, [x3, #16]
    msr mair_el1, x4
    msr tcr_el1, x5
    msr ttbr0_el1, x6
    isb
    tlbi vmalle1
    ic iallu
    dsb nsh
    isb
    msr sctlr_el1, x7
    isb
    msr daifclr, #4             // report system errors
    mov x0, x19
    bl secondary_main
2:  wfe
    b 2b

.section .text.vectors, "ax"
.balign 2048
vectors:
.set n, 0
.rept 16
    .balign 128
    mov x4, x30
    mov x0, #n
    b fault_entry
    .set n, n + 1
.endr
fault_entry:
    mrs x6, mpidr_el1
    ubfx x6, x6, #8, #3         // the core's number
    add x6, x6, #1
    adrp x5, __fault_stacks
    add x5, x5, :lo12:__fault_stacks
    add x5, x5, x6, lsl #14
    mov sp, x5
    mrs x1, esr_el1
    mrs x2, elr_el1
    mrs x3, far_el1
    adr x5, _start
    bl kernel_fault
