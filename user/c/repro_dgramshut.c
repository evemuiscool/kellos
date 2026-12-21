/* Syzkaller regression: a blocking send to a datagram AF_UNIX socket whose queue is full
 * and which stopped receiving (shutdown(SHUT_RD)) looped forever with interrupts off: the
 * wait ended because of the shutdown, and the send didn't look at it. Linux: EPIPE, without
 * SIGPIPE, also for a sender that shut down its own sending.
 * Passes if every call returns Linux's answer (a broken kernel hangs). */
#include "sys.h"

#define SYS_socket 41
#define SYS_connect 42
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_shutdown 48
#define SYS_bind 49
#define SYS_socketpair 53
#define AF_UNIX 1
#define SOCK_DGRAM 2
#define SHUT_RD 0
#define SHUT_WR 1
#define MSG_DONTWAIT 0x40
#define EAGAIN 11
#define EPIPE 32

static int fails;
static void check(const char *what, long r, long want) {
    if (r != want) { print("repro_dgramshut: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++; }
}

static char buf[64];
static long send(int s, int flags) { return syscall6(SYS_sendto, s, (long)"x", 1, flags, 0, 0); }
static long recv(int s) { return syscall6(SYS_recvfrom, s, (long)buf, sizeof buf, MSG_DONTWAIT, 0, 0); }
static long shut(int s, int how) { return syscall3(SYS_shutdown, s, how, 0); }
static void pair(int s[2]) { check("socketpair", syscall6(SYS_socketpair, AF_UNIX, SOCK_DGRAM, 0, (long)s, 0, 0), 0);
}
/* A receiver with a name and a sender connected to it. (The two ends of a socketpair have no
 * queue limit on Linux: there a sender waits for its own buffer, whatever the receiver does.) */
static void named(int s[2]) {
    static struct { unsigned short family; char name[6]; } a = { AF_UNIX, { 0, 'd', 's', 'h', 'u', '0' } };
    a.name[5]++;
    s[0] = syscall3(SYS_socket, AF_UNIX, SOCK_DGRAM, 0);
    s[1] = syscall3(SYS_socket, AF_UNIX, SOCK_DGRAM, 0);
    check("bind", syscall3(SYS_bind, s[0], &a, sizeof a), 0);
    check("connect", syscall3(SYS_connect, s[1], &a, sizeof a), 0);
}
static void fill(int s) {
    long r, n = 0;
    while ((r = send(s, MSG_DONTWAIT)) == 1 && n < 100000) n++;
    check("filling the queue", r, -EAGAIN);
}

int main(void) {
    int s[2], st = 0;
    /* A full queue, then the receiver shuts down: what syzkaller ran
     * (with a socketpair). */
    named(s);
    fill(s[1]);
    check("shutdown(SHUT_RD)", shut(s[0], SHUT_RD), 0);
    check("send to a full, shut socket", send(s[1], 0), -EPIPE);
    check("the same with write", write(s[1], "x", 1), -EPIPE);
    check("what was queued is still there", recv(s[0]), 1);
    close(s[0]); close(s[1]);

    /* An empty queue makes no difference. */
    pair(s);
    check("shutdown(SHUT_RD)", shut(s[0], SHUT_RD), 0);
    check("send to a shut socket", send(s[1], 0), -EPIPE);
    check("send the other way", send(s[0], 0), 1);
    close(s[0]); close(s[1]);

    /* The sender's own side. */
    pair(s);
    check("shutdown(SHUT_WR)", shut(s[1], SHUT_WR), 0);
    check("send after it", send(s[1], 0), -EPIPE);
    close(s[0]); close(s[1]);

    /* A shutdown while a sender waits (Linux looks again once a datagram is taken). */
    named(s);
    fill(s[1]);
    long pid = fork();
    if (pid == 0) exit(send(s[1], 0) == -EPIPE ? 0 : 1);
    struct timespec t = { 0, 100000000 };
    nanosleep(&t);
    check("shutdown(SHUT_RD)", shut(s[0], SHUT_RD), 0);
    check("take one", recv(s[0]), 1);
    check("wait for the sender", wait4(pid, &st, 0, 0), pid);
    check("the waiting sender's status", st, 0);

    if (fails) return 1;
    print("repro_dgramshut: ok\n");
    return 0;
}
