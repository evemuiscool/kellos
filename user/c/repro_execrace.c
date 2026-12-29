/* Syzkaller regression: two threads of a process calling execve at the same time each told
 * the other to exit and then waited for it, for ever and unkillably. What was left of the
 * process kept its files open, a TAP device among them: every later sandbox failed.
 * Passes if one of the two execve calls wins every time: the process becomes the new
 * program, under its old pid, and exits. */
#include "sys.h"

#define SYS_clone 56
#define SYS_exit_group 231
#define ROUNDS 200
/* CLONE_VM | FS | FILES | SIGHAND | THREAD | SYSVSEM */
#define THREAD_FLAGS 0x50f00

static char stacks[2][16384] __attribute__((aligned(16)));
static volatile int ready;
static char *args[] = { "repro_execrace", "child", 0 };
static char *env[] = { 0 };

static void racer(void) {
    __atomic_add_fetch(&ready, 1, __ATOMIC_SEQ_CST);
    while (__atomic_load_n(&ready, __ATOMIC_SEQ_CST) < 2) __asm__ volatile("pause");
    syscall3(SYS_execve, "/usr/bin/repro_execrace", args, env);
    syscall3(SYS_exit_group, 3, 0, 0);
}

static void thread(char *top) {
    long r;
    __asm__ volatile(
        "xor %%edx, %%edx\n xor %%r10d, %%r10d\n xor %%r8d, %%r8d\n syscall\n"
        "test %%rax, %%rax\n jnz 1f\n xor %%ebp, %%ebp\n call *%%rbx\n ud2\n1:\n"
        : "=a"(r) : "a"((long)SYS_clone), "D"((long)THREAD_FLAGS), "S"(top), "b"(racer)
        : "rcx", "rdx", "r8", "r10", "r11", "memory");
    if (r < 0) syscall3(SYS_exit_group, 4, 0, 0);
}

int main(int argc, char **argv) {
    if (argc > 1) return 0;
    for (int k = 0; k < ROUNDS; k++) {
        long pid = fork();
        if (pid == 0) {
            /* The leader races too in every other round; else it only waits. */
            thread(stacks[0] + sizeof stacks[0]);
            if (k & 1) racer();
            thread(stacks[1] + sizeof stacks[1]);
            for (;;) { struct timespec t = { 1, 0 }; nanosleep(&t); }
        }
        int st = -1;
        long r = 0;
        for (int t = 0; t < 500 && r == 0; t++) {
            r = wait4(pid, &st, 1 /* WNOHANG */, 0);
            if (r == 0) { struct timespec d = { 0, 10000000 }; nanosleep(&d); }
        }
        if (r != pid || st != 0) {
            print("repro_execrace: FAIL round "); print_num(k); print(": wait4 "); print_num(r);
            print(", status "); print_num(st); print("\n");
            return 1;
        }
    }
    print("repro_execrace: ok\n");
    return 0;
}
