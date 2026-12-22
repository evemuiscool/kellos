/* waitid, by system call: exits, signals, stops and continues, WNOWAIT, WNOHANG, process
 * groups, what an empty answer looks like, and errors; and wait4 for a process group.
 * Runs on Linux too, 64-bit and (-m32) 32-bit. */
#include "sys.h"

#ifdef __i386__
#define WAITID 284
#define INTS 3 /* where si_pid is */
#define LONGS 19
#else
#define WAITID 247
#define INTS 4
#define LONGS 19
#endif
enum { ALL, PID, PGID };
enum { NOHANG = 1, STOPPED = 2, EXITED = 4, CONTINUED = 8, NOWAIT = 0x1000000 };
enum { ECHILD = 10, EFAULT = 14, EINVAL = 22, KILL = 9, CHLD = 17, CONT = 18, STOP = 19 };

static int fails;
static void check_(const char *what, int ok) { print(ok ? "ok   " : "FAIL "); print(what); print("\n"); if (!ok) fails++; }
#define check(what, ok) check_(what, !!(ok))

static int si[33]; /* the last one is a guard */
static long waitid(int which, long id, int options) {
    for (int i = 0; i < 33; i++) si[i] = 0x5a5a5a5a;
    return syscall6(WAITID, which, id, (long)si, options, 0, 0);
}
static int is(int pid, int code, int status) {
    return si[0] == CHLD && si[1] == 0 && si[2] == code && si[INTS] == pid && si[INTS + 1] == (int)getuid() && si[INTS + 2] == status && si[32] == 0x5a5a5a5a;
}
static int empty(void) { return si[0] == 0 && si[1] == 0 && si[2] == 0 && si[INTS] == 0 && si[INTS + 1] == 0 && si[INTS + 2] == 0; }
static void msleep(long ms) { long t[2] = { ms / 1000, ms % 1000 * 1000000 }; syscall3(SYS_nanosleep, t, 0, 0); }
static long child(int code) { long p = fork(); if (p == 0) exit(code); return p; }
static long sleeper(void) { long p = fork(); if (p == 0) for (;;) msleep(1000); return p; }

int main(void) {
    long p, q, r;
    int st = 0;
    check("no children", waitid(ALL, 0, EXITED) == -ECHILD && empty());

    p = child(3);
    check("WNOWAIT leaves it", waitid(PID, p, EXITED | NOWAIT) == 0 && is(p, 1, 3));
    check("still there", waitid(ALL, 0, EXITED | NOWAIT) == 0 && is(p, 1, 3));
    check("not asked for exits", waitid(PID, p, STOPPED | NOHANG) == -ECHILD);
    check("reaped", waitid(PID, p, EXITED) == 0 && is(p, 1, 3));
    check("gone", waitid(PID, p, EXITED) == -ECHILD);

    p = sleeper();
    check("WNOHANG", waitid(PID, p, EXITED | STOPPED | NOHANG) == 0 && empty());
    kill(p, STOP);
    check("stopped", waitid(PID, p, STOPPED | NOWAIT) == 0 && is(p, 5, STOP) && waitid(PID, p, STOPPED) == 0 && is(p, 5, STOP));
    check("only once", waitid(PID, p, STOPPED | NOHANG) == 0 && empty());
    kill(p, CONT);
    check("continued", waitid(PID, p, CONTINUED | NOWAIT) == 0 && is(p, 6, CONT) && waitid(PID, p, CONTINUED) == 0 && is(p, 6, CONT));
    kill(p, KILL);
    check("killed", waitid(PID, p, EXITED) == 0 && is(p, 2, KILL));

    /* Process groups: q in its own, p in ours. */
    q = sleeper(); syscall3(SYS_setpgid, q, q, 0);
    p = child(7);
    check("P_PGID: ours", waitid(PGID, syscall3(SYS_getpgrp, 0, 0, 0), EXITED) == 0 && is(p, 1, 7));
    check("P_PGID: none left", waitid(PGID, syscall3(SYS_getpgrp, 0, 0, 0), EXITED) == -ECHILD);
    check("wait4(0) is our group", (r = wait4(0, &st, NOHANG, 0)) == -ECHILD);
    kill(q, KILL);
    check("P_PGID: the other", waitid(PGID, q, EXITED) == 0 && is(q, 2, KILL));
    p = child(1); q = child(2);
    r = wait4(p, &st, 0, 0);
    check("wait4: one pid", r == p && st == 1 << 8);
    check("P_ALL", waitid(ALL, 12345, EXITED) == 0 && is(q, 1, 2));

    /* A null siginfo, and the usage. */
    p = child(0);
    long ru[LONGS]; for (int i = 0; i < LONGS; i++) ru[i] = 0x77;
    check("no siginfo, rusage", syscall6(WAITID, PID, p, 0, EXITED, (long)ru, 0) == 0 && ru[17] != 0x77 && ru[18] == 0x77);
    p = sleeper();
    ru[0] = 0x77;
    check("rusage untouched", syscall6(WAITID, PID, p, 0, EXITED | NOHANG, (long)ru, 0) == 0 && ru[0] == 0x77);
    kill(p, KILL); wait4(p, 0, 0, 0);

    check("options", waitid(ALL, 0, 0) == -EINVAL && waitid(ALL, 0, NOHANG) == -EINVAL && waitid(ALL, 0, EXITED | 0x40) == -EINVAL);
    check("ids", waitid(PID, 0, EXITED) == -EINVAL && waitid(PGID, -1, EXITED) == -EINVAL && waitid(9, 1, EXITED) == -EINVAL);
    p = child(0);
    check("EFAULT", syscall6(WAITID, PID, p, 8, EXITED, 0, 0) == -EFAULT);
    wait4(-1, 0, NOHANG, 0);
    print(fails ? "waitidtest FAILED\n" : "waitidtest ok\n");
    return fails != 0;
}
