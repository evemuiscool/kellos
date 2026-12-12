/* timerfd, signalfd, inotify (stub), sched_*scheduler (stubs) and /dev/shm: what GLib
 * and Firefox need. timerfd: one-shot and periodic expiry counts, blocking read,
 * gettime, disarm, absolute time, poll. signalfd: a blocked signal read as
 * signalfd_siginfo, poll, a blocking read woken by another process's kill, mask
 * change. */
#include "sys.h"

#define SYS_poll 7
#define SYS_rt_sigprocmask 14
#define SYS_sched_setscheduler 144
#define SYS_sched_getscheduler 145
#define SYS_sched_getparam 143
#define SYS_inotify_init1 294
#define SYS_inotify_add_watch 254
#define SYS_inotify_rm_watch 255
#define SYS_timerfd_create 283
#define SYS_timerfd_settime 286
#define SYS_timerfd_gettime 287
#define SYS_signalfd4 289
#define SYS_ftruncate 77
#define EAGAIN 11
#define EINVAL 22
#define ENOENT 2
#define POLLIN 1
#define NONBLOCK 0x800
#define CLOEXEC 0x80000
#define CLOCK_MONOTONIC 1
#define SIGUSR1 10
#define SIGUSR2 12

struct pollfd { int fd; short events, revents; };
struct its { long is, ins, vs, vns; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("fdtimertest: FAIL "); print(what); print("\n"); fails++; }
}
static short readable(int fd, int ms) {
    struct pollfd p = { fd, POLLIN, 0 };
    return syscall3(SYS_poll, &p, 1, ms) > 0 && (p.revents & POLLIN);
}
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }
static long now_ms(void) { struct timespec t; syscall3(SYS_clock_gettime, CLOCK_MONOTONIC, &t, 0); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static long settime(int fd, int flags, long value_ms, long interval_ms, struct its *old) {
    struct its n = { interval_ms / 1000, (interval_ms % 1000) * 1000000, value_ms / 1000, (value_ms % 1000) * 1000000 };
    return syscall6(SYS_timerfd_settime, fd, flags, (long)&n, (long)old, 0, 0);
}
static unsigned long u64;

int main(void) {
    /* ---- timerfd ---- */
    int t = syscall3(SYS_timerfd_create, CLOCK_MONOTONIC, NONBLOCK | CLOEXEC, 0);
    check("timerfd_create", t >= 0);
    check("bad clock: EINVAL", syscall3(SYS_timerfd_create, 99, 0, 0) == -EINVAL);
    check("disarmed: EAGAIN", read(t, &u64, 8) == -EAGAIN);
    check("disarmed: not readable", !readable(t, 0));
    check("one-shot 30 ms", settime(t, 0, 30, 0, 0) == 0);
    struct its cur;
    check("gettime while armed", syscall3(SYS_timerfd_gettime, t, &cur, 0) == 0 && cur.vs == 0 && cur.vns > 0 && cur.vns <= 30000000 && cur.is == 0 && cur.ins == 0);
    check("not yet", read(t, &u64, 8) == -EAGAIN);
    check("poll wakes on expiry", readable(t, 1000));
    check("one expiry", read(t, &u64, 8) == 8 && u64 == 1);
    check("gettime after: disarmed", syscall3(SYS_timerfd_gettime, t, &cur, 0) == 0 && cur.vs == 0 && cur.vns == 0);
    check("periodic 10 ms", settime(t, 0, 10, 10, 0) == 0);
    sleep_ms(55);
    check("periodic: several expiries counted", read(t, &u64, 8) == 8 && u64 >= 4 && u64 <= 6);
    struct its old;
    check("disarm returns old", settime(t, 0, 0, 0, &old) == 0 && old.is == 0 && old.ins == 10000000);
    sleep_ms(30);
    check("disarmed: nothing more", read(t, &u64, 8) == -EAGAIN);
    struct timespec n; syscall3(SYS_clock_gettime, CLOCK_MONOTONIC, &n, 0);
    long at = n.tv_sec * 1000 + n.tv_nsec / 1000000 + 20;
    check("absolute", settime(t, 1, at, 0, 0) == 0);
    check("absolute fires", readable(t, 1000) && read(t, &u64, 8) == 8 && u64 == 1);
    check("short read: EINVAL", read(t, &u64, 4) == -EINVAL);
    check("bad itimerspec: EINVAL", settime(t, 0, -5, 0, 0) == -EINVAL);
    close(t);
    /* A blocking read sleeps until the expiry. */
    int tb = syscall3(SYS_timerfd_create, CLOCK_MONOTONIC, 0, 0);
    long t0 = now_ms();
    settime(tb, 0, 40, 0, 0);
    check("blocking read", read(tb, &u64, 8) == 8 && u64 == 1);
    long dt = now_ms() - t0;
    check("blocking read waited ~40 ms", dt >= 39 && dt < 500);
    close(tb);
    print("ok timerfd\n");

    /* ---- signalfd ---- */
    unsigned long mask = (1UL << (SIGUSR1 - 1)) | (1UL << (SIGUSR2 - 1));
    check("block USR1/USR2", syscall6(SYS_rt_sigprocmask, 0, (long)&mask, 0, 8, 0, 0) == 0);
    unsigned long one = 1UL << (SIGUSR1 - 1);
    int s = syscall6(SYS_signalfd4, -1, (long)&one, 8, NONBLOCK, 0, 0);
    check("signalfd4", s >= 0);
    unsigned char info[256];
    check("nothing pending: EAGAIN", read(s, info, 128) == -EAGAIN);
    check("short buffer: EINVAL", read(s, info, 64) == -EINVAL);
    kill(getpid(), SIGUSR2);
    check("a signal outside the mask: not readable", !readable(s, 0));
    kill(getpid(), SIGUSR1);
    check("readable", readable(s, 0));
    check("read one siginfo", read(s, info, 256) == 128 && *(unsigned *)info == SIGUSR1);
    check("taken", !readable(s, 0));
    check("change mask", syscall6(SYS_signalfd4, s, (long)&mask, 8, 0, 0, 0) == s);
    check("USR2 now readable", readable(s, 0) && read(s, info, 128) == 128 && *(unsigned *)info == SIGUSR2);
    close(s);
    /* A blocking read woken by another process's kill. */
    int sb = syscall6(SYS_signalfd4, -1, (long)&one, 8, 0, 0, 0);
    long me = getpid();
    long pid = fork();
    if (pid == 0) { sleep_ms(40); kill(me, SIGUSR1); exit(0); }
    check("blocking read woken by kill", read(sb, info, 128) == 128 && *(unsigned *)info == SIGUSR1);
    int st; wait4(pid, &st, 0, 0);
    close(sb);
    print("ok signalfd\n");

    /* ---- inotify (stub), scheduler stubs, /dev/shm ---- */
    int in = syscall3(SYS_inotify_init1, NONBLOCK, 0, 0);
    check("inotify_init1", in >= 0);
    long wd = syscall3(SYS_inotify_add_watch, in, "/tmp", 0xfff);
    check("add_watch", wd >= 1);
    check("add_watch on a missing path: ENOENT", syscall3(SYS_inotify_add_watch, in, "/nonexistent", 0xfff) == -ENOENT);
    check("no events", read(in, info, 256) == -EAGAIN && !readable(in, 0));
    check("rm_watch", syscall3(SYS_inotify_rm_watch, in, wd, 0) == 0);
    close(in);
    long param = 0;
    check("sched_setscheduler", syscall3(SYS_sched_setscheduler, 0, 0, &param) == 0);
    check("sched_getscheduler: SCHED_OTHER", syscall3(SYS_sched_getscheduler, 0, 0, 0) == 0);
    check("sched_getparam", syscall3(SYS_sched_getparam, 0, &param, 0) == 0 && param == 0);
    int shm = open("/dev/shm/fdtimertest", 0102 /* O_RDWR|O_CREAT */, 0600);
    check("create in /dev/shm", shm >= 0);
    check("ftruncate", syscall3(SYS_ftruncate, shm, 8192, 0) == 0);
    char *p = mmap(0, 8192, 3, 1 /* MAP_SHARED */, shm, 0);
    check("mmap", (long)p > 0);
    if ((long)p > 0) { p[4096] = 42; check("shared write", p[4096] == 42); munmap(p, 8192); }
    close(shm);
    check("unlink", unlink("/dev/shm/fdtimertest") == 0);
    print("ok misc\n");

    if (fails) { print("fdtimertest: failures\n"); return 1; }
    print("all fdtimer tests passed\n");
    return 0;
}
