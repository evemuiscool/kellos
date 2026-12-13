/* The Kellos ABI note: link this into a program to brand it as a Kellos-native
 * binary (docs/abi.md). The kernel then runs it with the Kellos personality.
 *
 *   Elf64_Nhdr { n_namesz = 7, n_descsz = 4, n_type = NT_KELLOS_ABI (1) }
 *   name "Kellos\0" (padded to 8), desc: u32 ABI version (1)
 *
 * The section is allocated (SHF_ALLOC) and SHT_NOTE, so the linker puts it in a
 * PT_NOTE segment. KELLOS_ABI_VERSION may be overridden (tests use a bad one). */
#ifndef KELLOS_ABI_VERSION
#define KELLOS_ABI_VERSION 1
#endif
    .section .note.kellos.abi, "a", @note
    .balign 4
    .long 7                     /* n_namesz: "Kellos\0" */
    .long 4                     /* n_descsz */
    .long 1                     /* n_type: NT_KELLOS_ABI */
    .asciz "Kellos"
    .balign 4
    .long KELLOS_ABI_VERSION    /* desc: ABI version */
    .balign 4
    .section .note.GNU-stack, "", @progbits
