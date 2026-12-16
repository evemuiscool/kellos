/* Syzkaller regression: a clone() child given a non-canonical stack pointer took a stack
 * segment fault (#SS) on its first push. The IDT had no #SS gate, the #GP for that made
 * it a double fault and the kernel panicked. Linux: the child dies of SIGBUS. Passes if it
 * does, and the same for a push through a non-canonical rsp set by hand. */
#include "sys.h"

#define SYS_clone 56
#define SIGCHLD 17
#define SIGBUS 7
#define BAD 0x5d9fe89099066739L

int main(void) {
    int fails = 0;
    for (int how = 0; how < 2; how++) {
        long child;
        if (how == 0) {
            /* The child never touches the C stack: it pushes straight after the syscall. */
            __asm__ volatile("syscall\n\ttest %%rax, %%rax\n\tjnz 1f\n\tpush %%rax\n1:"
                             : "=a"(child) : "a"(SYS_clone), "D"((long)SIGCHLD), "S"(BAD) : "rcx", "r11", "memory");
        } else {
            child = fork();
            if (child == 0) __asm__ volatile("mov %0, %%rsp\n\tpush %%rax" : : "r"(BAD) : "memory");
        }
        int st = 0;
        if (child < 0 || wait4(child, &st, 0, 0) != child || WTERMSIG(st) != SIGBUS) {
            print("repro_badstack: FAIL "); print(how ? "fork + mov" : "clone"); print(": status "); print_hex(st); print("\n"); fails++;
        }
    }
    if (fails) return 1;
    print("repro_badstack: ok\n");
    return 0;
}
