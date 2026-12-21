/* POSIX timers and rt_sigtimedwait, by system call: the signal's siginfo in a handler
 * and from sigtimedwait, periods and overruns, absolute times, gettime, SIGEV_NONE,
 * SIGEV_THREAD_ID, timers sharing a signal, ignored signals, delete, fork and errors.
 * Runs on Linux too, 64-bit and (-m32) 32-bit with both sizes of time. */
#include "sys.h"

typedef long long s64;
#ifdef __i386__
#define SIGPROCMASK 175
#define SIGWAIT 421
#define T_CREATE 259
#define T_SETTIME 409
#define T_GETTIME 408
#define T_OVERRUN 262
#define T_DELETE 263
#define GETTID 224
#define CLOCK_NOW 403
#define SA_RESTORER_ 0
#else
#define SIGPROCMASK 14
#define SIGWAIT 128
#define T_CREATE 222
#define T_SETTIME 223
#define T_GETTIME 224
#define T_OVERRUN 225
#define T_DELETE 226
#define GETTID 186
#define CLOCK_NOW 228
#define SA_RESTORER_ 0x04000000
__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
#endif
#define SA_SIGINFO 4
#define USR1 10
#define USR2 12
#define ALRM 14
#define CHLD 17
#define RT 40
#define SI_TIMER -2
#define EAGAIN 11
#define EINVAL 22
#define MS 1000000LL

struct ksigaction { void (*handler)(int, int *, void *); unsigned long flags; void (*restorer)(void); unsigned mask[2]; };
struct sigevent { void *value; int signo, notify, tid; int pad[12]; };
/* The parts of siginfo_t a timer fills in. */
struct info { int signo, err, code;
#ifndef __i386__
    int pad;
#endif
    int id, overrun; void *value; int rest[28]; };
struct spec { s64 is, ins, vs, vns; };

static int fails;
static void check(const char *what, int ok) { print(ok ? "ok   " : "FAIL "); print(what); print("\n"); if (!ok) fails++; }

static volatile int got;
static struct info last;
static void handler(int sig, int *si, void *uc) { (void)sig; (void)uc; got++; last = *(struct info *)si; }
static void action(int sig, void *h) {
    struct ksigaction a = { h, SA_SIGINFO | SA_RESTORER_, 0, { 0, 0 } };
#ifndef __i386__
    a.restorer = restore_rt;
#endif
    syscall6(SYS_rt_sigaction, sig, (long)&a, 0, 8, 0, 0);
}
static void block(int how, int sig) {
    unsigned m[2] = { 0, 0 }; m[(sig - 1) / 32] = 1u << ((sig - 1) % 32);
    syscall6(SIGPROCMASK, how, (long)m, 0, 8, 0, 0);
}
static long sigwait_ms(int sig, struct info *i, long ms) {
    unsigned m[2] = { 0, 0 }; m[(sig - 1) / 32] = 1u << ((sig - 1) % 32);
    s64 ts[2] = { ms / 1000, ms % 1000 * MS };
    return syscall6(SIGWAIT, (long)m, (long)i, ms < 0 ? 0 : (long)ts, 8, 0, 0);
}
static int create(int clock, int notify, int sig, void *value, int tid) {
    struct sigevent e; for (unsigned i = 0; i < sizeof e / 4; i++) ((int *)&e)[i] = 0;
    e.value = value; e.signo = sig; e.notify = notify; e.tid = tid;
    int id = -1;
    long r = syscall3(T_CREATE, clock, &e, &id);
    return r < 0 ? r : id;
}
/* Nanoseconds to seconds and the rest (no libgcc on i386: divl, as the seconds fit). */
static void split(s64 ns, s64 *sec, s64 *rest) {
#ifdef __i386__
    unsigned q, m;
    __asm__("divl %4" : "=a"(q), "=d"(m) : "0"((unsigned)ns), "1"((unsigned)(ns >> 32)), "r"(1000000000u));
    *sec = q; *rest = m;
#else
    *sec = ns / 1000000000; *rest = ns % 1000000000;
#endif
}
static long set(int id, int flags, s64 value, s64 interval, struct spec *old) {
    struct spec s;
    split(interval, &s.is, &s.ins); split(value, &s.vs, &s.vns);
    return syscall6(T_SETTIME, id, flags, (long)&s, (long)old, 0, 0);
}
static s64 left(int id) { struct spec s; if (syscall3(T_GETTIME, id, &s, 0) < 0) return -1; return s.vs * 1000000000 + s.vns; }
static s64 now(int clock) { s64 t[2]; syscall3(CLOCK_NOW, clock, t, 0); return t[0] * 1000000000 + t[1]; }
/* Sleep to a time, whatever signals come. */
static void until(s64 t) { while (now(1) < t) sigwait_ms(63, 0, 5); }

int main(void) {
    struct info i;
    int me = syscall3(GETTID, 0, 0, 0);

    /* Taken with sigtimedwait. */
    block(0, USR1); block(0, USR2); block(0, RT); block(0, 63);
    s64 t0 = now(1);
    check("sigtimedwait times out: EAGAIN", sigwait_ms(USR1, &i, 60) == -EAGAIN && now(1) - t0 >= 60 * MS);
    check("and polls with a zero timeout", sigwait_ms(USR1, &i, 0) == -EAGAIN);
    kill(getpid(), USR1);
    check("it takes a pending signal", sigwait_ms(USR1, &i, -1) == USR1 && i.signo == USR1 && i.code != SI_TIMER);
    long p = fork();
    if (p == 0) { long ts[2] = { 0, 50 * MS }; syscall3(SYS_nanosleep, ts, 0, 0); kill(getppid(), USR2); exit(0); }
    check("and waits for one", sigwait_ms(USR2, &i, 5000) == USR2);
    wait4(p, 0, 0, 0);
    /* SIGCHLD is ignored by default, but not while blocked. */
    block(0, CHLD); sigwait_ms(CHLD, 0, 0);
    p = fork(); if (p == 0) exit(0);
    check("SIGCHLD, blocked, can be waited for", sigwait_ms(CHLD, &i, 5000) == CHLD);
    wait4(p, 0, 0, 0); block(1, CHLD);

    int t = create(1, 0, RT, &fails, 0);
    check("timer_create", t >= 0 && left(t) == 0);
    t0 = now(1);
    set(t, 0, 80 * MS, 0, 0);
    s64 l = left(t);
    check("timer_gettime counts down", l > 0 && l <= 80 * MS);
    check("one-shot: SI_TIMER with its id and value", sigwait_ms(RT, &i, 5000) == RT && i.code == SI_TIMER && i.id == t && i.value == &fails && i.overrun == 0);
    check("not early", now(1) - t0 >= 80 * MS);
    check("and once", sigwait_ms(RT, &i, 100) == -EAGAIN && left(t) == 0);

    set(t, 0, 20 * MS, 20 * MS, 0);
    int n = 0; for (int k = 0; k < 5; k++) n += sigwait_ms(RT, &i, 5000) == RT;
    check("periodic", n == 5);
    while (sigwait_ms(RT, &i, 0) == RT) {}
    until(now(1) + 210 * MS);
    check("overruns are counted", sigwait_ms(RT, &i, 5000) == RT && i.overrun >= 8 && syscall3(T_OVERRUN, t, 0, 0) == i.overrun);
    struct spec old;
    set(t, 0, 0, 0, &old);
    check("disarming returns the old setting", old.ins == 20 * MS && left(t) == 0);
    while (sigwait_ms(RT, &i, 0) == RT) {}
    check("and stops it", sigwait_ms(RT, &i, 60) == -EAGAIN);

    set(t, 1, now(1) + 50 * MS, 0, 0);
    check("absolute time", sigwait_ms(RT, &i, 5000) == RT);
    set(t, 1, 1, 0, 0);
    check("one already past fires at once", sigwait_ms(RT, &i, 5000) == RT);
    int rt = create(0, 0, RT, (void *)7, 0);
    t0 = now(1);
    set(rt, 1, now(0) + 50 * MS, 0, 0);
    check("absolute, CLOCK_REALTIME", sigwait_ms(RT, &i, 5000) == RT && i.id == rt && i.value == (void *)7 && now(1) - t0 >= 45 * MS);

    /* Two timers, one signal: both arrive. */
    set(t, 0, 10 * MS, 0, 0); set(rt, 0, 10 * MS, 0, 0);
    until(now(1) + 60 * MS);
    struct info j;
    check("timers sharing a signal each deliver it", sigwait_ms(RT, &i, 0) == RT && sigwait_ms(RT, &j, 0) == RT && i.id != j.id && sigwait_ms(RT, &j, 0) == -EAGAIN);
    check("timer_delete", syscall3(T_DELETE, rt, 0, 0) == 0 && syscall3(T_DELETE, rt, 0, 0) == -EINVAL && set(rt, 0, MS, 0, 0) == -EINVAL);

    /* In a handler. */
    action(USR1, handler); block(1, USR1);
    int h = create(1, 0, USR1, (void *)42, 0);
    set(h, 0, 20 * MS, 20 * MS, 0);
    s64 end = now(1) + 5000 * MS; while (got < 3 && now(1) < end) sigwait_ms(63, 0, 5);
    check("a handler gets the siginfo", got >= 3 && last.code == SI_TIMER && last.id == h && last.value == (void *)42);
    set(h, 0, 1, 1, 0);
    until(now(1) + 50 * MS);
    check("a 1 ns period doesn't hang the machine", got > 3);
    /* Ignored for a while, then handled again. */
    set(h, 0, 5 * MS, 5 * MS, 0);
    action(USR1, (void *)1); until(now(1) + 40 * MS); got = 0;
    action(USR1, handler); until(now(1) + 60 * MS);
    check("a periodic timer survives its signal being ignored", got > 0);
    syscall3(T_DELETE, h, 0, 0);

    int none = create(1, 1, 0, 0, 0);
    set(none, 0, 40 * MS, 40 * MS, 0);
    until(now(1) + 60 * MS);
    l = left(none);
    check("SIGEV_NONE only keeps time", l > 0 && l <= 40 * MS);
    int th = create(1, 4, RT, (void *)9, me);
    set(th, 0, 5 * MS, 0, 0);
    check("SIGEV_THREAD_ID", sigwait_ms(RT, &i, 5000) == RT && i.id == th);
    int def = -1;
    action(ALRM, handler); got = 0;
    check("no sigevent: SIGALRM", syscall3(T_CREATE, 1, 0, &def) == 0);
    set(def, 0, 5 * MS, 0, 0);
    end = now(1) + 5000 * MS; while (!got && now(1) < end) sigwait_ms(63, 0, 5);
    check("with the id as value", got == 1 && last.signo == ALRM && (long)last.value == def);

    p = fork();
    if (p == 0) exit(syscall3(T_DELETE, t, 0, 0) == -EINVAL ? 0 : 1);
    int st = 1; wait4(p, &st, 0, 0);
    check("fork doesn't inherit timers", st == 0);
    check("bad clock, signal, notify, thread", create(99, 0, RT, 0, 0) == -EINVAL && create(1, 0, 65, 0, 0) == -EINVAL &&
          create(1, 7, RT, 0, 0) == -EINVAL && create(1, 4, RT, 0, 1) == -EINVAL);
    struct spec bad = { 0, 0, 0, 1000000000 };
    check("bad timespec", syscall6(T_SETTIME, t, 0, (long)&bad, 0, 0, 0) == -EINVAL);
#ifdef __i386__
    /* The calls with 32-bit times. */
    int s32[4] = { 0, 30 * MS, 0, 30 * MS }, c32[4] = { 0 }, ts32[2] = { 5, 0 };
    unsigned m[2] = { 0, 1u << (RT - 33) };
    check("32-bit times", syscall6(260, t, 0, (long)s32, 0, 0, 0) == 0 && syscall3(261, t, c32, 0) == 0 && c32[1] == 30 * MS &&
          c32[3] > 0 && c32[3] <= 30 * MS && syscall6(177, (long)m, (long)&i, (long)ts32, 8, 0, 0) == RT && i.id == t);
#endif
    print(fails ? "ptimertest FAILED\n" : "ptimertest ok\n");
    return fails;
}
