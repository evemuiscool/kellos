/* Exercises user signal handlers: kill to self, alarm + pause, SIGCHLD,
 * sigprocmask blocking, FPU state preservation, EINTR from a blocking read. */
#include "sys.h"

__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);

struct ksigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };
#define SA_RESTORER 0x04000000

static int on(int sig, void (*h)(int)) {
    struct ksigaction a = { h, SA_RESTORER, restore_rt, 0 };
    return syscall6(SYS_rt_sigaction, sig, (long)&a, 0, 8, 0, 0);
}
static long sigmask(int how, unsigned long set) {
    unsigned long old;
    syscall6(14 /* rt_sigprocmask */, how, (long)&set, (long)&old, 8, 0, 0);
    return old;
}

static volatile int got[65];
static volatile double fp_in_handler;
static void handler(int sig) {
    got[sig]++;
    /* Trash SSE registers: the interrupted code must not notice. */
    volatile double x = 1.5;
    for (int i = 0; i < 10; i++) x = x * 3.25 + 1.0;
    fp_in_handler = x;
}

static int fails;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL "); print(what); print("\n");
    if (!ok) fails++;
}

int main(void) {
    on(10, handler); /* SIGUSR1 */
    volatile double before = 2.0 / 3.0;
    kill(getpid(), 10);
    check("SIGUSR1 handler ran on return from kill()", got[10] == 1);
    check("floating point state survived the handler", before == 2.0 / 3.0 && fp_in_handler > 1000);

    sigmask(0 /* SIG_BLOCK */, 1UL << (10 - 1));
    kill(getpid(), 10);
    check("blocked signal stays pending", got[10] == 1);
    sigmask(1 /* SIG_UNBLOCK */, 1UL << (10 - 1));
    getpid(); /* any syscall return delivers it */
    check("unblocking delivers it", got[10] == 2);

    on(14, handler); /* SIGALRM */
    syscall3(37 /* alarm */, 1, 0, 0);
    long r = syscall3(34 /* pause */, 0, 0, 0);
    check("alarm(1) + pause() -> handler, pause returns EINTR", got[14] == 1 && r == -4);

    on(17, handler); /* SIGCHLD */
    long pid = fork();
    if (pid == 0) exit(7);
    int st;
    while (wait4(pid, &st, 0, 0) == -4) {}
    check("SIGCHLD handler ran when the child exited", got[17] >= 1 && WEXITSTATUS(st) == 7);

    syscall3(37, 1, 0, 0);
    char c;
    int fds[2]; pipe(fds);
    r = read(fds[0], &c, 1); /* nobody writes: the alarm interrupts it */
    check("blocking read interrupted with EINTR", r == -4 && got[14] == 2);

    print(fails ? "SIGNAL TESTS FAILED\n" : "all signal tests passed\n");
    return fails;
}
