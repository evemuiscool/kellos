/* Syzkaller regression: PR_SET_PDEATHSIG was accepted and did nothing, so a stopped test
 * process outlived its sandbox and kept its TAP device: every later sandbox failed.
 * Passes if a child with a parent-death signal of SIGKILL, stopped and ignoring SIGHUP,
 * dies with its parent, and the setting reads back, isn't inherited and is dropped when the
 * effective uid changes. */
#include "sys.h"

#define SYS_poll 7
#define SYS_setresuid 117
#define SYS_prctl 157
#define PR_SET_PDEATHSIG 1
#define PR_GET_PDEATHSIG 2
#define SIGHUP 1
#define SIGSTOP 19
#define WUNTRACED 2
#define EINVAL 22

static int fails;
static void check(const char *what, long r, long want) {
    if (r != want) { print("repro_pdeath: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++; }
}
static long set(unsigned long sig) { return syscall3(SYS_prctl, PR_SET_PDEATHSIG, sig, 0); }
static int get(void) { int v = -1; long r = syscall3(SYS_prctl, PR_GET_PDEATHSIG, &v, 0); return r ? (int)r : v; }
static void naps(long s) { struct timespec t = { s, 0 }; nanosleep(&t); }

int main(void) {
    int st = 0, p[2];
    check("at first", get(), 0);
    check("signal 65", set(65), -EINVAL);
    check("set", set(SIGTERM), 0);
    check("read back", get(), SIGTERM);
    long pid = fork();
    if (pid == 0) {
        if (get() != 0) exit(1);          /* not inherited */
        if (getuid() == 0) {
            set(SIGTERM);
            if (syscall3(SYS_setresuid, -1, 1000, -1) || get() != 0) exit(2);
        }
        exit(0);
    }
    check("wait", wait4(pid, &st, 0, 0), pid);
    check("child's status", st, 0);
    check("clear", set(0), 0);

    /* us -> middle -> stopped child holding the pipe open. */
    check("pipe", pipe(p), 0);
    pid = fork();
    if (pid == 0) {
        long c = fork();
        if (c == 0) {
            signal_set(SIGHUP, 1);        /* an orphaned stopped job gets SIGHUP, SIGCONT */
            set(SIGKILL);
            kill(getpid(), SIGSTOP);
            naps(20);
            exit(0);
        }
        int s = 0;
        wait4(c, &s, WUNTRACED, 0);
        exit((s & 0xff) == 0x7f ? 0 : 3);
    }
    close(p[1]);
    check("wait for the middle one", wait4(pid, &st, 0, 0), pid);
    check("its status", st, 0);
    struct { int fd; short events, revents; } pfd = { p[0], 1, 0 };
    char c;
    check("the child's end of the pipe closes", syscall3(SYS_poll, &pfd, 1, 5000), 1);
    if (!fails) check("end of file", read(p[0], &c, 1), 0);

    if (fails) return 1;
    print("repro_pdeath: ok\n");
    return 0;
}
