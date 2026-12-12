/* epoll(7): epoll_create/create1/ctl/wait/pwait/pwait2.
 * Argument errors; level-triggered, edge-triggered and one-shot pipes; EPOLLOUT and
 * EPOLLHUP; closing the last fd of a watched file drops it (a dup keeps it); maxevents
 * and round-robin; a blocking wait woken from another process and timeouts; nested
 * epolls, loops (ELOOP) and poll() on an epoll fd; unix sockets; epoll_wait is never
 * restarted after a handler (EINTR, even with SA_RESTART); pwait's signal mask. Each
 * group prints "ok NAME"; failures print "FAIL". */
#include "sys.h"

#define SYS_poll 7
#define SYS_rt_sigprocmask 14
#define SYS_setitimer 38
#define SYS_socketpair 53
#define SYS_epoll_create 213
#define SYS_epoll_wait 232
#define SYS_epoll_ctl 233
#define SYS_epoll_pwait 281
#define SYS_eventfd2 290
#define SYS_epoll_create1 291
#define SYS_pipe2 293
#define SYS_epoll_pwait2 441

#define EPOLLIN 0x1
#define EPOLLOUT 0x4
#define EPOLLERR 0x8
#define EPOLLHUP 0x10
#define EPOLLEXCLUSIVE (1u << 28)
#define EPOLLONESHOT (1u << 30)
#define EPOLLET (1u << 31)
#define EPOLL_CTL_ADD 1
#define EPOLL_CTL_DEL 2
#define EPOLL_CTL_MOD 3
#define EPOLL_CLOEXEC 0x80000
#define O_NONBLOCK 0x800
#define AF_UNIX 1
#define SOCK_STREAM 1
#define SIGALRM 14
#define EBADF 9
#define EAGAIN 11
#define EEXIST 17
#define EINVAL 22
#define EPERM 1
#define EINTR 4
#define ELOOP 40
#define POLLIN 1

struct epoll_event { unsigned events; unsigned long data; } __attribute__((packed));
struct pollfd { int fd; short events, revents; };

__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
struct ksigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };
static volatile int alarms;
static void on_alarm(int sig) { alarms++; }

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("epolltest: FAIL "); print(what); print("\n"); fails++; }
}
static void group(const char *name, int before) {
    if (fails == before) { print("ok "); print(name); print("\n"); }
}

static long create1(int flags) { return syscall3(SYS_epoll_create1, flags, 0, 0); }
static long ctl(int ep, int op, int fd, unsigned events, unsigned long data) {
    struct epoll_event e = { events, data };
    return syscall6(SYS_epoll_ctl, ep, op, fd, (long)&e, 0, 0);
}
static struct epoll_event evs[8];
static long ewait(int ep, int max, int timeout) { return syscall6(SYS_epoll_wait, ep, (long)evs, max, timeout, 0, 0); }
static long pwait(int ep, int max, int timeout, unsigned long *mask) {
    return syscall6(SYS_epoll_pwait, ep, (long)evs, max, timeout, (long)mask, 8);
}
static long efd(unsigned init) { return syscall3(SYS_eventfd2, init, O_NONBLOCK, 0); }
static long put(int fd, unsigned long v) { return write(fd, &v, 8); }
static long pipe2(int p[2], int flags) { return syscall3(SYS_pipe2, p, flags, 0); }
static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }
static void itimer_ms(long ms) { long v[4] = { 0, 0, ms / 1000, (ms % 1000) * 1000 }; syscall3(SYS_setitimer, 0, v, 0); }
static unsigned long sigmask_now(void) { unsigned long m = 0; syscall6(SYS_rt_sigprocmask, 0, 0, (long)&m, 8, 0, 0); return m; }
static void sigmask_set(unsigned long m) { syscall6(SYS_rt_sigprocmask, 2, (long)&m, 0, 8, 0, 0); }

static void errors(void) {
    int f = fails;
    check("epoll_create(0): EINVAL", syscall3(SYS_epoll_create, 0, 0, 0) == -EINVAL);
    long old = syscall3(SYS_epoll_create, 1, 0, 0);
    check("epoll_create(1)", old >= 0);
    close(old);
    check("epoll_create1(bad flags): EINVAL", create1(1) == -EINVAL);
    int ep = create1(EPOLL_CLOEXEC);
    check("epoll_create1(EPOLL_CLOEXEC)", ep >= 0);
    int p[2];
    pipe2(p, O_NONBLOCK);
    int dir = open("/", O_RDONLY | O_DIRECTORY, 0);
    check("ctl: bad fd: EBADF", ctl(ep, EPOLL_CTL_ADD, 999, EPOLLIN, 0) == -EBADF);
    check("ctl: bad epfd: EBADF", ctl(999, EPOLL_CTL_ADD, p[0], EPOLLIN, 0) == -EBADF);
    check("ctl: epfd not an epoll: EINVAL", ctl(p[1], EPOLL_CTL_ADD, p[0], EPOLLIN, 0) == -EINVAL);
    check("ctl: epoll in itself: EINVAL", ctl(ep, EPOLL_CTL_ADD, ep, EPOLLIN, 0) == -EINVAL);
    check("ctl: directory: EPERM", ctl(ep, EPOLL_CTL_ADD, dir, EPOLLIN, 0) == -EPERM);
    check("ctl: MOD missing: ENOENT", ctl(ep, EPOLL_CTL_MOD, p[0], EPOLLIN, 0) == -ENOENT);
    check("ctl: DEL missing: ENOENT", ctl(ep, EPOLL_CTL_DEL, p[0], 0, 0) == -ENOENT);
    check("ctl: ADD", ctl(ep, EPOLL_CTL_ADD, p[0], EPOLLIN, 0) == 0);
    check("ctl: ADD again: EEXIST", ctl(ep, EPOLL_CTL_ADD, p[0], EPOLLIN, 0) == -EEXIST);
    check("ctl: bad op: EINVAL", ctl(ep, 9, p[0], EPOLLIN, 0) == -EINVAL);
    check("ctl: MOD with EPOLLEXCLUSIVE: EINVAL", ctl(ep, EPOLL_CTL_MOD, p[0], EPOLLIN | EPOLLEXCLUSIVE, 0) == -EINVAL);
    check("ctl: EXCLUSIVE|ONESHOT: EINVAL", ctl(ep, EPOLL_CTL_ADD, p[1], EPOLLOUT | EPOLLEXCLUSIVE | EPOLLONESHOT, 0) == -EINVAL);
    check("ctl: ADD with EPOLLEXCLUSIVE", ctl(ep, EPOLL_CTL_ADD, p[1], EPOLLOUT | EPOLLEXCLUSIVE, 0) == 0);
    check("ctl: DEL (NULL event)", syscall6(SYS_epoll_ctl, ep, EPOLL_CTL_DEL, p[0], 0, 0, 0) == 0);
    check("wait: maxevents 0: EINVAL", ewait(ep, 0, 0) == -EINVAL);
    check("wait: not an epoll: EINVAL", ewait(p[0], 1, 0) == -EINVAL);
    check("wait: bad buffer: EFAULT", syscall6(SYS_epoll_wait, ep, 0, 1, 0, 0, 0) == -14);
    check("pwait: bad sigsetsize: EINVAL", syscall6(SYS_epoll_pwait, ep, (long)evs, 1, 0, (long)evs, 4) == -EINVAL);
    close(dir); close(p[0]); close(p[1]); close(ep);
    group("errors", f);
}

static void level(void) {
    int f = fails;
    int ep = create1(0), p[2];
    pipe2(p, O_NONBLOCK);
    ctl(ep, EPOLL_CTL_ADD, p[0], EPOLLIN, 0x1234567890abcdefUL);
    check("LT: empty pipe: nothing", ewait(ep, 8, 0) == 0);
    write(p[1], "x", 1);
    check("LT: data: one event", ewait(ep, 8, 0) == 1 && evs[0].events == EPOLLIN && evs[0].data == 0x1234567890abcdefUL);
    check("LT: still there", ewait(ep, 8, 0) == 1);
    char c;
    read(p[0], &c, 1);
    check("LT: drained: nothing", ewait(ep, 8, 0) == 0);
    check("LT: write end EPOLLOUT", ctl(ep, EPOLL_CTL_ADD, p[1], EPOLLOUT, 7) == 0 && ewait(ep, 8, 0) == 1 && evs[0].events == EPOLLOUT && evs[0].data == 7);
    check("MOD changes data", ctl(ep, EPOLL_CTL_MOD, p[1], EPOLLOUT, 8) == 0 && ewait(ep, 8, 0) == 1 && evs[0].data == 8);
    ctl(ep, EPOLL_CTL_DEL, p[1], 0, 0);
    close(p[1]);
    check("HUP after the writer closes", ewait(ep, 8, 0) == 1 && (evs[0].events & EPOLLHUP));
    close(p[0]); close(ep);
    group("level", f);
}

static void edge(void) {
    int f = fails;
    int ep = create1(0), p[2];
    pipe2(p, O_NONBLOCK);
    ctl(ep, EPOLL_CTL_ADD, p[0], EPOLLIN | EPOLLET, 1);
    write(p[1], "ab", 2);
    check("ET: first event", ewait(ep, 8, 0) == 1 && evs[0].events == EPOLLIN);
    check("ET: not again without new data", ewait(ep, 8, 0) == 0);
    write(p[1], "c", 1);
    check("ET: new data: again", ewait(ep, 8, 0) == 1);
    char b[8];
    check("ET: read all", read(p[0], b, 8) == 3 && read(p[0], b, 8) == -EAGAIN);
    check("ET: drained: nothing", ewait(ep, 8, 0) == 0);

    ctl(ep, EPOLL_CTL_DEL, p[0], 0, 0);
    ctl(ep, EPOLL_CTL_ADD, p[0], EPOLLIN | EPOLLONESHOT, 2);
    write(p[1], "d", 1);
    check("ONESHOT: fires", ewait(ep, 8, 0) == 1 && evs[0].data == 2);
    write(p[1], "e", 1);
    check("ONESHOT: disarmed", ewait(ep, 8, 0) == 0);
    check("ONESHOT: MOD re-arms", ctl(ep, EPOLL_CTL_MOD, p[0], EPOLLIN | EPOLLONESHOT, 3) == 0 && ewait(ep, 8, 0) == 1 && evs[0].data == 3);
    close(p[0]); close(p[1]); close(ep);
    group("edge", f);
}

static void closing(void) {
    int f = fails;
    int ep = create1(0);
    int e = efd(1);
    ctl(ep, EPOLL_CTL_ADD, e, EPOLLIN, 5);
    int d = dup2(e, 20);
    close(e);
    check("closed fd, file still open (dup): reported", ewait(ep, 8, 0) == 1 && evs[0].data == 5);
    close(d);
    check("last fd closed: gone", ewait(ep, 8, 0) == 0);
    int e2 = efd(1); /* likely the same fd number as e */
    check("same fd number, new file: ADD works", ctl(ep, EPOLL_CTL_ADD, e2, EPOLLIN, 6) == 0);
    check("new file reported", ewait(ep, 8, 0) == 1 && evs[0].data == 6);
    close(e2);

    /* Round-robin: three ready, two at a time: the third comes in the second batch. */
    int a = efd(1), b = efd(1), c = efd(1);
    ctl(ep, EPOLL_CTL_ADD, a, EPOLLIN, 'a');
    ctl(ep, EPOLL_CTL_ADD, b, EPOLLIN, 'b');
    ctl(ep, EPOLL_CTL_ADD, c, EPOLLIN, 'c');
    check("maxevents 2 of 3", ewait(ep, 2, 0) == 2);
    unsigned long first = evs[0].data, second = evs[1].data;
    check("maxevents: second batch", ewait(ep, 2, 0) == 2);
    int saw_c = first == 'c' || second == 'c' || evs[0].data == 'c' || evs[1].data == 'c';
    check("round-robin: the third is not starved", saw_c);
    close(a); close(b); close(c); close(ep);
    group("closing", f);
}

static void blocking(void) {
    int f = fails;
    int ep = create1(0);
    int e = efd(0);
    ctl(ep, EPOLL_CTL_ADD, e, EPOLLIN, 9);
    long t = now_ms();
    check("timeout 50 ms: nothing", ewait(ep, 8, 50) == 0);
    t = now_ms() - t;
    check("timeout: waited about 50 ms", t >= 40 && t < 1000);
    long pid = fork();
    if (pid == 0) { sleep_ms(50); put(e, 1); exit(0); }
    check("blocked wait woken by the child's write", ewait(ep, 8, -1) == 1 && evs[0].data == 9);
    int st;
    wait4(pid, &st, 0, 0);

    struct timespec ts = { 0, 20 * 1000000 };
    unsigned long v; read(e, &v, 8);
    t = now_ms();
    check("pwait2: 20 ms timeout", syscall6(SYS_epoll_pwait2, ep, (long)evs, 8, (long)&ts, 0, 0) == 0);
    check("pwait2: waited", now_ms() - t >= 15);
    struct timespec bad = { 0, 1000000000 };
    check("pwait2: bad timespec: EINVAL", syscall6(SYS_epoll_pwait2, ep, (long)evs, 8, (long)&bad, 0, 0) == -EINVAL);
    close(e); close(ep);
    group("blocking", f);
}

static void nested(void) {
    int f = fails;
    int inner = create1(0), outer = create1(0), e = efd(0);
    ctl(inner, EPOLL_CTL_ADD, e, EPOLLIN, 1);
    check("epoll in epoll", ctl(outer, EPOLL_CTL_ADD, inner, EPOLLIN, 2) == 0);
    check("loop: ELOOP", ctl(inner, EPOLL_CTL_ADD, outer, EPOLLIN, 3) == -ELOOP);
    check("inner idle: outer quiet", ewait(outer, 8, 0) == 0);
    struct pollfd pf = { inner, POLLIN, 0 };
    check("poll(epoll fd): idle", syscall3(SYS_poll, &pf, 1, 0) == 0);
    long pid = fork();
    if (pid == 0) { sleep_ms(30); put(e, 1); exit(0); }
    check("outer woken through inner", ewait(outer, 8, 2000) == 1 && evs[0].data == 2 && evs[0].events == EPOLLIN);
    check("poll(epoll fd): readable", syscall3(SYS_poll, &pf, 1, 0) == 1 && pf.revents == POLLIN);
    check("inner reports the eventfd", ewait(inner, 8, 0) == 1 && evs[0].data == 1);
    int st;
    wait4(pid, &st, 0, 0);

    /* Depth: a chain of 6 epolls is too deep. */
    int ch[6]; ch[0] = create1(0);
    int r = 0;
    for (int i = 1; i < 6; i++) { ch[i] = create1(0); r = ctl(ch[i], EPOLL_CTL_ADD, ch[i - 1], EPOLLIN, 0); if (r) break; }
    check("nesting too deep: ELOOP", r == -ELOOP);
    for (int i = 0; i < 6; i++) close(ch[i]);
    close(e); close(inner); close(outer);
    group("nested", f);
}

static void sockets(void) {
    int f = fails;
    int sv[2];
    check("socketpair", syscall6(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, (long)sv, 0, 0) == 0);
    int ep = create1(0);
    ctl(ep, EPOLL_CTL_ADD, sv[0], EPOLLIN, 4);
    check("socket: idle", ewait(ep, 8, 0) == 0);
    long pid = fork();
    if (pid == 0) { sleep_ms(30); write(sv[1], "hi", 2); exit(0); }
    check("socket: woken by the peer's write", ewait(ep, 8, 2000) == 1 && evs[0].data == 4 && (evs[0].events & EPOLLIN));
    char b[4];
    check("socket: read it", read(sv[0], b, 4) == 2);
    int st;
    wait4(pid, &st, 0, 0);
    close(sv[1]);
    check("socket: peer closed: HUP or IN", ewait(ep, 8, 1000) == 1 && (evs[0].events & (EPOLLIN | EPOLLHUP)));
    close(sv[0]); close(ep);
    group("sockets", f);
}

static void signals(void) {
    int f = fails;
    struct ksigaction a = { on_alarm, 0x04000000 | 0x10000000 /* SA_RESTORER|SA_RESTART */, restore_rt, 0 };
    syscall6(SYS_rt_sigaction, SIGALRM, (long)&a, 0, 8, 0, 0);
    int ep = create1(0), e = efd(0);
    ctl(ep, EPOLL_CTL_ADD, e, EPOLLIN, 0);
    unsigned long alrm = 1UL << (SIGALRM - 1);

    alarms = 0;
    itimer_ms(30);
    check("handler: EINTR even with SA_RESTART", ewait(ep, 8, -1) == -EINTR && alarms == 1);

    /* SIGALRM blocked by pwait's mask: the wait times out, then the handler runs. */
    alarms = 0;
    itimer_ms(20);
    long t = now_ms();
    check("pwait mask blocks the signal: timeout", pwait(ep, 8, 100, &alrm) == 0);
    check("pwait: slept the whole timeout", now_ms() - t >= 90);
    check("pwait: handler ran after the wait", alarms == 1);
    check("pwait: mask back to normal", sigmask_now() == 0);

    /* Blocked normally, let through by pwait's mask: EINTR, and blocked again after. */
    sigmask_set(alrm);
    alarms = 0;
    itimer_ms(20);
    unsigned long none = 0;
    check("pwait unblocks the signal: EINTR", pwait(ep, 8, 2000, &none) == -EINTR);
    check("pwait: handler ran", alarms == 1);
    check("pwait: old mask restored", sigmask_now() == alrm);
    sigmask_set(0);
    close(e); close(ep);
    group("signals", f);
}

int main(void) {
    errors();
    level();
    edge();
    closing();
    blocking();
    nested();
    sockets();
    signals();
    if (fails) return 1;
    print("epolltest: all ok\n");
    return 0;
}
