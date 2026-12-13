/* Trinity regressions (fuzz/bugs/trinity e2a8bf1d36, aa4751377a, a9878bb27f): huge or
 * malformed user times and lengths overflowed u64/usize arithmetic and panicked the
 * kernel. clock_nanosleep computed sec * 1e9 + nsec unchecked; sendmsg checked a control
 * message with off + cmsg_len > len. Same pattern fixed in nanosleep, setitimer/alarm,
 * ppoll/pselect6/select/poll, SO_RCVTIMEO waits (inet and unix) and iovec length sums.
 * Passes if every call returns Linux's answer and the kernel is still up. */
#include "sys.h"

#define SYS_poll 7
#define SYS_select 23
#define SYS_alarm 37
#define SYS_setitimer 38
#define SYS_socket 41
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_sendmsg 46
#define SYS_bind 49
#define SYS_getsockname 51
#define SYS_socketpair 53
#define SYS_setsockopt 54
#define SYS_pselect6 270
#define SYS_ppoll 271
#define SYS_clock_nanosleep 230
#define AF_UNIX 1
#define AF_INET 2
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOL_SOCKET 1
#define SO_RCVTIMEO 20
#define SOL_IP 0
#define IP_PKTINFO 8
#define EINVAL 22
#define BIG 0x7fffffffffffffffL

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("repro_timeouts: FAIL "); print(what); print("\n"); fails++; }
}

struct ts { long s, ns; };
struct iov { void *base; unsigned long len; };
struct msghdr { void *name; unsigned long namelen; struct iov *iov; unsigned long iovlen;
                void *ctl; unsigned long ctllen; long flags; };
struct sin { unsigned short fam, port; unsigned addr; char zero[8]; };

/* A child that must still be asleep when killed 100 ms later (a huge but valid time). */
static void sleeps_forever(const char *what, long nr, long a, long b, long c, long d, long e) {
    long pid = fork();
    if (pid == 0) { syscall6(nr, a, b, c, d, e, 0); exit(7); }
    struct ts t = { 0, 100000000 };
    syscall3(SYS_nanosleep, &t, 0, 0);
    int st = 0;
    check(what, wait4(pid, &st, 1 /* WNOHANG */, 0) == 0);
    kill(pid, 9);
    wait4(pid, &st, 0, 0);
}

int main(void) {
    /* clock_nanosleep / nanosleep: invalid -> EINVAL, huge -> sleeps. */
    struct ts bad1 = { 0x4189374bc6L, 0x7fffffffffffL }, bad2 = { -1, 0 }, huge = { BIG, 999999999 };
    check("clock_nanosleep nsec", syscall3(SYS_clock_nanosleep, 1, 0, &bad1) == -EINVAL);
    check("clock_nanosleep abs nsec", syscall3(SYS_clock_nanosleep, 0, 1, &bad1) == -EINVAL);
    check("clock_nanosleep neg", syscall3(SYS_clock_nanosleep, 1, 0, &bad2) == -EINVAL);
    check("nanosleep neg", syscall3(SYS_nanosleep, &bad2, 0, 0) == -EINVAL);
    sleeps_forever("clock_nanosleep huge", SYS_clock_nanosleep, 1, 0, (long)&huge, 0, 0);
    sleeps_forever("clock_nanosleep abs huge", SYS_clock_nanosleep, 0, 1, (long)&huge, 0, 0);

    /* setitimer / alarm. */
    long itv[4] = { BIG, 999999, BIG, 999999 }, old[4], badv[4] = { 0, 0, 1, 1000000 }, zero[4] = { 0 };
    check("setitimer huge", syscall3(SYS_setitimer, 0, itv, old) == 0);
    check("setitimer usec", syscall3(SYS_setitimer, 0, badv, 0) == -EINVAL);
    check("setitimer off", syscall3(SYS_setitimer, 0, zero, 0) == 0);
    syscall3(SYS_alarm, -1L, 0, 0);
    syscall3(SYS_alarm, 0, 0, 0);

    /* ppoll / pselect6 / select / poll on a readable pipe with huge timeouts. */
    int p[2];
    pipe(p);
    write(p[1], "x", 1);
    struct { int fd; short ev, rev; } pfd = { p[0], 1, 0 };
    check("ppoll huge", syscall6(SYS_ppoll, (long)&pfd, 1, (long)&huge, 0, 8, 0) == 1);
    check("ppoll bad", syscall6(SYS_ppoll, (long)&pfd, 1, (long)&bad1, 0, 8, 0) == -EINVAL);
    check("poll int timeout", syscall3(SYS_poll, &pfd, 1, 0x123456787fffffffL) == 1);
    unsigned long set = 1UL << p[0];
    check("pselect6 huge", syscall6(SYS_pselect6, p[0] + 1, (long)&set, 0, 0, (long)&huge, 0) == 1);
    long tv[2] = { BIG, 999999 };
    set = 1UL << p[0];
    check("select huge", syscall6(SYS_select, p[0] + 1, (long)&set, 0, 0, (long)tv, 0) == 1);
    long badtv[2] = { 0, 1000000 };
    check("select bad", syscall6(SYS_select, p[0] + 1, (long)&set, 0, 0, (long)badtv, 0) == -EINVAL);

    /* SO_RCVTIMEO of ~forever, then a blocking receive that has data waiting. */
    int sv[2];
    char buf[8];
    check("socketpair", syscall6(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, (long)sv, 0, 0) == 0);
    check("unix rcvtimeo", syscall6(SYS_setsockopt, sv[0], SOL_SOCKET, SO_RCVTIMEO, (long)tv, 16, 0) == 0);
    write(sv[1], "y", 1);
    check("unix recv", read(sv[0], buf, 1) == 1);

    int u = syscall3(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    struct sin a = { AF_INET, 0, 0x0100007f, { 0 } };
    unsigned long alen = sizeof a;
    check("udp bind", syscall3(SYS_bind, u, &a, sizeof a) == 0);
    check("udp name", syscall3(SYS_getsockname, u, &a, &alen) == 0);
    check("udp rcvtimeo", syscall6(SYS_setsockopt, u, SOL_SOCKET, SO_RCVTIMEO, (long)tv, 16, 0) == 0);

    /* sendmsg: a control message whose length would wrap off + len, and iovecs whose
     * lengths sum past 2^64. */
    long ctl[4] = { -1L, SOL_IP | ((long)IP_PKTINFO << 32), 0, 0 };
    struct iov one = { "z", 1 };
    struct msghdr m = { &a, sizeof a, &one, 1, ctl, sizeof ctl, 0 };
    long r = syscall3(SYS_sendmsg, u, &m, 0);
    check("sendmsg cmsg len", r == 1 || r == -EINVAL);
    struct iov two[2] = { { "z", 1UL << 63 }, { "z", 1UL << 63 } };
    m.iov = two; m.iovlen = 2; m.ctl = 0; m.ctllen = 0;
    check("sendmsg iov sum", syscall3(SYS_sendmsg, u, &m, 0) < 0);
    check("udp send", syscall6(SYS_sendto, u, (long)"w", 1, 0, (long)&a, sizeof a) == 1);
    check("udp recv", syscall6(SYS_recvfrom, u, (long)buf, sizeof buf, 0, 0, 0) == 1);

    if (fails) return 1;
    print("repro_timeouts: ok\n");
    return 0;
}
