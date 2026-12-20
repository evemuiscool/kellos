/* Program entry: the kernel starts us with rsp -> argc, argv..., NULL, envp..., NULL, auxv. */
#include "sys.h"

int main(int argc, char **argv, char **envp);
char **environ;

#ifdef __i386__
__attribute__((naked, noreturn)) void _start(void) {
    __asm__ volatile("mov %esp, %eax\n"
                     "and $-16, %esp\n"
                     "sub $12, %esp\n"
                     "push %eax\n"
                     "call cstart\n"
                     "ud2\n");
}
#else
__attribute__((naked, noreturn)) void _start(void) {
    __asm__ volatile("mov %rsp, %rdi\n"
                     "and $-16, %rsp\n"
                     "call cstart\n"
                     "ud2\n");
}
#endif

__attribute__((noreturn, used)) void cstart(long *sp) {
    int argc = (int)sp[0];
    char **argv = (char **)(sp + 1);
    environ = argv + argc + 1;
    exit(main(argc, argv, environ));
}

/* gcc may emit calls to these even in freestanding mode. */
void *memset(void *d, int c, size_t n) { unsigned char *p = d; while (n--) *p++ = (unsigned char)c; return d; }
void *memcpy(void *d, const void *s, size_t n) { unsigned char *a = d; const unsigned char *b = s; while (n--) *a++ = *b++; return d; }
