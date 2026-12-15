/* seccomp as browser sandboxes use it: probing for support, filters that refuse, trap and
 * kill, SIGSYS handlers that emulate the call, inheritance, and TSYNC across threads.
 * Each case runs in a child (filters can't be removed). Prints "seccomptest: all ok" when
 * every check passes; runs on Linux too. */
#include "sys.h"

#define SYS_rt_sigprocmask 14
#define SYS_rt_sigreturn 15
#define SYS_sched_yield 24
#define SYS_clone 56
#define SYS_prctl 157
#define SYS_gettid 186
#define SYS_exit_group 231
#define SYS_seccomp 317
#define PR_GET_SECCOMP 21
#define PR_SET_SECCOMP 22
#define PR_SET_NO_NEW_PRIVS 38
#define PR_GET_NO_NEW_PRIVS 39
#define FILTER 1
#define TSYNC 1
#define SIGSYS 31
#define EPERM 1
#define EACCES 13
#define EFAULT 14
#define EINVAL 22
#define KILL_PROCESS 0x80000000u
#define KILL_THREAD 0u
#define TRAP 0x00030000u
#define ERRNO 0x00050000u
#define ALLOW 0x7fff0000u
#define SA_SIGINFO 4
#define SA_RESTORER 0x04000000

struct insn { unsigned short code; unsigned char jt, jf; unsigned k; };
struct prog { unsigned short len; struct insn *f; };

__asm__("restorer: mov $15, %eax\n syscall\n");
extern void restorer(void);

static int failed;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL ");
    print(what);
    print("\n");
    if (!ok) failed = 1;
}

static long prctl(long op, long a, long b) { return syscall6(SYS_prctl, op, a, b, 0, 0, 0); }

/* Verdict `v` for system call `nr`, allow the others. */
static long filter(int nr, unsigned v, int flags) {
    struct insn f[] = {{0x20, 0, 0, 0}, {0x15, 0, 1, nr}, {0x06, 0, 0, v}, {0x06, 0, 0, ALLOW}};
    struct prog p = {4, f};
    return syscall3(SYS_seccomp, FILTER, flags, &p);
}

/* The wait status of a child running `f`, which returns its exit code. */
static int in_child(int (*f)(void)) {
    int st = -1;
    long p = fork();
    if (p == 0) {
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0);
        syscall3(SYS_exit_group, f(), 0, 0);
    }
    wait4(p, &st, 0, 0);
    return st;
}
static int exited_with(int st, int code) { return WIFEXITED(st) && WEXITSTATUS(st) == code; }

static int probe(void) {
    if (prctl(PR_SET_SECCOMP, 2, 0) != -EFAULT) return 1;
    if (syscall3(SYS_seccomp, FILTER, TSYNC, 0) != -EFAULT) return 2;
    if (syscall3(SYS_seccomp, FILTER, 0x8000, 0) != -EINVAL) return 3;
    if (prctl(PR_GET_SECCOMP, 0, 0) != 0 || prctl(PR_GET_NO_NEW_PRIVS, 0, 0) != 1) return 4;
    struct insn loop[] = {{0x05, 0, 0, 5}, {0x06, 0, 0, ALLOW}};
    struct prog bad = {2, loop};
    if (syscall3(SYS_seccomp, FILTER, 0, &bad) != -EINVAL) return 5;
    return 0;
}

static int refuse(void) {
    if (filter(SYS_getppid, ERRNO | 77, 0)) return 1;
    if (getppid() != -77 || getpid() <= 0 || prctl(PR_GET_SECCOMP, 0, 0) != 2) return 2;
    /* A later, laxer filter can't undo it; a stricter one wins. */
    if (filter(SYS_getuid, ERRNO | EPERM, 0) || getppid() != -77 || getuid() != -EPERM) return 3;
    /* Children have the filters too. */
    int st;
    long p = fork();
    if (p == 0) exit(getppid() == -77 ? 5 : 6);
    wait4(p, &st, 0, 0);
    return exited_with(st, 5) ? 0 : 4;
}

/* By address: the arguments a filter sees are the ones passed. */
static int arguments(void) {
    struct insn f[] = {
        {0x20, 0, 0, 0}, {0x15, 0, 5, SYS_kill},
        {0x20, 0, 0, 24}, {0x15, 0, 3, 0x55667788}, /* args[1], low half */
        {0x20, 0, 0, 28}, {0x15, 0, 1, 0x11223344}, /* high half */
        {0x06, 0, 0, ERRNO | 99}, {0x06, 0, 0, ALLOW}};
    struct prog p = {8, f};
    if (syscall3(SYS_seccomp, FILTER, 0, &p)) return 1;
    if (syscall3(SYS_kill, getpid(), 0x1122334455667788, 0) != -99) return 2;
    return syscall3(SYS_kill, getpid(), 0, 0) == 0 ? 0 : 3;
}

/* SIGSYS handler: the broker's part. Checks what it is told and makes the call's result. */
static volatile int traps, bad;
static void on_sys(int sig, int *info, void *uc) {
    long *g = (long *)((char *)uc + 40); /* r8 r9 r10 r11 r12-15 rdi rsi rbp rbx rdx rax rcx rsp rip */
    traps++;
    if (sig != SIGSYS || info[0] != SIGSYS || info[1] != 42 || info[2] != 1) bad |= 1;
    if (*(long *)(info + 4) != g[16]) bad |= 2;            /* si_call_addr == rip */
    if (info[6] != SYS_open || g[13] != SYS_open) bad |= 4; /* si_syscall == rax */
    if ((unsigned)info[7] != 0xc000003e) bad |= 8;         /* si_arch */
    if (g[9] != 0x1234 || g[12] != 0x5678) bad |= 16;      /* arguments 2 and 3 */
    g[13] = 1000 + traps;
}
static void handle(void (*h)(int, int *, void *)) {
    long act[4] = {(long)h, SA_SIGINFO | SA_RESTORER, (long)restorer, 0};
    syscall6(SYS_rt_sigaction, SIGSYS, (long)act, 0, 8, 0, 0);
}
static int trap(void) {
    handle(on_sys);
    if (filter(SYS_open, TRAP | 42, 0)) return 1;
    for (int i = 1; i <= 100; i++)
        if (open("/etc/passwd", 0x1234, 0x5678) != 1000 + i) return 2;
    return bad ? 100 + bad : traps == 100 ? 0 : 3;
}
static int trap_unhandled(void) { filter(SYS_open, TRAP, 0); open("/", 0, 0); return 1; }
static int trap_blocked(void) {
    unsigned long set = 1ul << (SIGSYS - 1);
    handle(on_sys);
    filter(SYS_open, TRAP, 0);
    syscall6(SYS_rt_sigprocmask, 0, (long)&set, 0, 8, 0, 0);
    open("/", 0, 0);
    return 1;
}
static int kill_process(void) { filter(SYS_getppid, KILL_PROCESS, 0); getppid(); return 1; }
static int kill_thread(void) { filter(SYS_getppid, KILL_THREAD, 0); getppid(); return 1; }
static int strict(void) {
    if (prctl(PR_SET_SECCOMP, 1, 0)) return 1;
    write(1, "", 0);
    getpid();
    return 1;
}

/* Filters outlive execve. */
static int across_exec(void) {
    char *argv[] = {"seccomptest", "getppid", 0}, *envp[] = {0};
    filter(SYS_getppid, KILL_PROCESS, 0);
    long p = fork(); /* this program again, told by its argument to make the call */
    if (p == 0) {
        execve("/proc/self/exe", argv, envp);
        exit(1);
    }
    int st;
    wait4(p, &st, 0, 0);
    return WTERMSIG(st) == SIGSYS ? 0 : 1;
}

/* Threads: started before the filter, spinning in user mode or making calls, and one
 * that keeps starting others while the filter is set. */
static volatile int go, refused, alive, spawned;
static char stacks[200][4096] __attribute__((aligned(16)));
static long thread(int (*fn)(void), int n) {
    /* VM FS FILES SIGHAND THREAD SYSVSEM */
    long ret, *sp = (long *)(stacks[n] + sizeof stacks[n]);
    sp -= 3; /* 16-byte aligned once fn is popped */
    *sp = (long)fn;
    __asm__ volatile("syscall\n test %%rax, %%rax\n jnz 1f\n pop %%rax\n call *%%rax\n"
                     " mov $60, %%eax\n xor %%edi, %%edi\n syscall\n1:"
                     : "=a"(ret) : "a"((long)SYS_clone), "D"(0x50f00L), "S"(sp), "d"(0L)
                     : "rcx", "r11", "r8", "r9", "r10", "memory");
    return ret;
}
static int spinner(void) {
    __sync_fetch_and_add(&alive, 1);
    while (!go) __asm__ volatile("pause");
    if (getppid() == -77) __sync_fetch_and_add(&refused, 1);
    __sync_fetch_and_sub(&alive, 1);
    return 0;
}
static int spawner(void) {
    for (int i = 10; i < 200; i++)
        if (thread(spinner, i) > 0) __sync_fetch_and_add(&spawned, 1);
    return 0;
}
static int tsync(void) {
    for (int i = 0; i < 4; i++) thread(spinner, i);
    while (alive < 4) syscall3(SYS_sched_yield, 0, 0, 0);
    thread(spawner, 4);
    while (spawned < 20) {}
    if (filter(SYS_getppid, ERRNO | 77, TSYNC)) return 1;
    while (spawned < 190) syscall3(SYS_sched_yield, 0, 0, 0);
    while (alive < 194) syscall3(SYS_sched_yield, 0, 0, 0);
    go = 1;
    while (alive > 0) syscall3(SYS_sched_yield, 0, 0, 0);
    return refused == 194 ? 0 : 2;
}
/* A thread with a filter of its own can't be synced: its id is returned. */
static int loner(void) {
    filter(SYS_getuid, ERRNO | 1, 0);
    alive = 1;
    while (!go) syscall3(SYS_sched_yield, 0, 0, 0);
    return 0;
}
static int tsync_diverged(void) {
    long t = thread(loner, 0);
    while (!alive) syscall3(SYS_sched_yield, 0, 0, 0);
    long r = filter(SYS_getppid, ERRNO | 77, TSYNC);
    long still = getppid();
    go = 1;
    return r == t && still != -77 ? 0 : 1;
}

/* Thousands of filters: the limit holds, and freeing the chain doesn't recurse. */
static int many(void) {
    struct insn f = {0x06, 0, 0, ALLOW};
    struct prog p = {1, &f};
    int n = 0;
    long r;
    while ((r = syscall3(SYS_seccomp, FILTER, 0, &p)) == 0) n++;
    return r == -12 && n == 32767 / 5 + 1 ? 0 : 1;
}

int main(int argc, char **argv) {
    if (argc > 1) { getppid(); return 1; }
    check("support is found the way browsers look for it", exited_with(in_child(probe), 0));
    check("a refused call returns the filter's errno; children inherit", exited_with(in_child(refuse), 0));
    check("filters see all 64 bits of the arguments", exited_with(in_child(arguments), 0));
    check("a trapped call's result comes from the SIGSYS handler", exited_with(in_child(trap), 0));
    check("an unhandled trap kills with SIGSYS", WTERMSIG(in_child(trap_unhandled)) == SIGSYS);
    check("a blocked trap kills with SIGSYS", WTERMSIG(in_child(trap_blocked)) == SIGSYS);
    check("KILL_PROCESS kills with SIGSYS", WTERMSIG(in_child(kill_process)) == SIGSYS);
    check("KILL_THREAD kills a single thread's process", WTERMSIG(in_child(kill_thread)) == SIGSYS);
    check("strict mode allows write and kills at getpid", WTERMSIG(in_child(strict)) == SIGKILL || WTERMSIG(in_child(strict)) == SIGSYS);
    check("filters are kept by execve", exited_with(in_child(across_exec), 0));
    check("TSYNC reaches every thread, also ones being started", exited_with(in_child(tsync), 0));
    check("TSYNC names a thread with its own filter", exited_with(in_child(tsync_diverged), 0));
    check("the filter limit, and freeing that many", exited_with(in_child(many), 0));
    print(failed ? "seccomptest: FAILED\n" : "seccomptest: all ok\n");
    return failed;
}
