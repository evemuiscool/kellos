/* The start of an i386 glibc program, for hosts without 32-bit development files
 * (tools/install-glibc32.sh): crt1.o's job, position-independent. */
    .globl _start
_start:
    xorl %ebp, %ebp
    popl %esi                   /* argc */
    movl %esp, %ecx             /* argv */
    andl $-16, %esp
    pushl %eax                  /* keeps the seven arguments aligned */
    pushl %esp                  /* stack_end */
    pushl %edx                  /* rtld_fini */
    pushl $0                    /* init and fini: since glibc 2.34, its own business */
    pushl $0
    pushl %ecx
    pushl %esi
    call 1f
1:  popl %ebx
    addl $_GLOBAL_OFFSET_TABLE_+(.-1b), %ebx
    leal main@GOTOFF(%ebx), %eax
    pushl %eax
    call *__libc_start_main@GOT(%ebx)
    hlt
    .hidden __dso_handle
    .globl __dso_handle
    .data
__dso_handle: .long 0
    .section .note.GNU-stack,"",@progbits
