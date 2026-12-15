/* What a process's end must look like from outside:
 *   - when SIGCHLD arrives, wait4(WNOHANG) finds the child (event loops rely on it: they
 *     get no second signal), also with the parent running on another CPU;
 *   - a process killed while it waits in poll() has its files closed: the other end of
 *     its socket sees the end of the stream;
 *   - after setsid() there is no controlling terminal: /dev/tty gives ENXIO.
 * Prints "exittest: all ok" when every check passes. */
#include "sys.h"

#define SYS_poll 7
#define SYS_socketpair 53
#define SYS_setsid 112
#define SIGCHLD 17
#define SA_RESTORER 0x04000000
#define POLLIN 1
#define ENXIO 6

struct pollfd { int fd; short events, revents; };
static int poll(struct pollfd *p, long n, int ms) { return syscall3(SYS_poll, p, n, ms); }

static volatile int got;
static void on_chld(int s) { (void)s; got = 1; }
__asm__("restorer: mov $15, %eax\n syscall\n");
extern void restorer(void);

static int failed;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL ");
    print(what);
    print("\n");
    if (!ok) failed = 1;
}

int main(void) {
    long act[4] = {(long)on_chld, SA_RESTORER, (long)restorer, 0};
    syscall6(SYS_rt_sigaction, SIGCHLD, (long)act, 0, 8, 0, 0);
    int missed = 0, st;
    for (int i = 0; i < 2000; i++) {
        got = 0;
        long p = fork();
        if (p == 0) exit(0);
        while (!got) getppid();
        if (wait4(-1, &st, WNOHANG, 0) != p) {
            missed++;
            while (wait4(p, &st, 0, 0) != p) {}
        }
    }
    check("wait4(WNOHANG) after SIGCHLD finds the child", missed == 0);
    signal_set(SIGCHLD, 0);

    int sv[2];
    syscall6(SYS_socketpair, 1, 1, 0, (long)sv, 0, 0);
    long p = fork();
    if (p == 0) {
        close(sv[0]);
        write(sv[1], "x", 1);
        struct pollfd w = {sv[1], POLLIN, 0};
        poll(&w, 1, -1);
        exit(0);
    }
    close(sv[1]);
    char c;
    read(sv[0], &c, 1); /* it is running */
    struct timespec t = {0, 200000000};
    nanosleep(&t); /* ... and now in poll() */
    kill(p, SIGTERM);
    wait4(p, &st, 0, 0);
    check("poll() ended by SIGTERM", WTERMSIG(st) == SIGTERM);
    struct pollfd r = {sv[0], POLLIN, 0};
    check("its socket is closed", poll(&r, 1, 2000) == 1 && read(sv[0], &c, 1) == 0);

    p = fork();
    if (p == 0) {
        syscall3(SYS_setsid, 0, 0, 0);
        exit(open("/dev/tty", O_RDWR, 0) == -ENXIO ? 0 : 1);
    }
    wait4(p, &st, 0, 0);
    check("no /dev/tty after setsid()", st == 0);

    print(failed ? "exittest: FAILED\n" : "exittest: all ok\n");
    return failed;
}
