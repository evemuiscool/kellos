/* Syzkaller regression: recv(MSG_WAITALL) on a stream AF_UNIX socket stopped in front of a
 * message with file descriptors (or, with SO_PASSCRED, from another sender), then waited for
 * data that was already there: it looped forever with interrupts off, deaf to SIGKILL.
 * Linux reads on into a message with descriptors and stops after it, stops in front of
 * another sender's, and sends nothing for an empty stream sendmsg, descriptors included.
 * Passes if every call returns Linux's answer (a broken kernel hangs). */
#include "sys.h"

#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_sendmsg 46
#define SYS_socketpair 53
#define SYS_setsockopt 54
#define AF_UNIX 1
#define SOCK_STREAM 1
#define SOL_SOCKET 1
#define SO_PASSCRED 16
#define SCM_RIGHTS 1
#define MSG_DONTWAIT 0x40
#define MSG_WAITALL 0x100
#define EAGAIN 11

struct iov { void *base; unsigned long len; };
struct msg { void *name; unsigned namelen; struct iov *iov; unsigned long iovlen; void *control; unsigned long controllen; int flags; };
struct cmsg { unsigned long len; int level, type; int fd, pad; };

static int fails;
static void check(const char *what, long r, long want) {
    if (r != want) { print("repro_waitall: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++; }
}

static char buf[64];
static long send(int s, const char *d, long n) { return syscall6(SYS_sendto, s, (long)d, n, 0, 0, 0); }
static long recv(int s, long n, int flags) { return syscall6(SYS_recvfrom, s, (long)buf, n, flags, 0, 0); }
static long send_fd(int s, char *d, long n) {
    struct cmsg c = { 20, SOL_SOCKET, SCM_RIGHTS, s, 0 };
    struct iov v = { d, n };
    struct msg m = { 0, 0, &v, 1, &c, sizeof c, 0 };
    return syscall3(SYS_sendmsg, s, &m, 0);
}

int main(void) {
    int s[2], one = 1;
    /* A byte, then a byte with a descriptor. */
    check("socketpair", syscall6(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, (long)s, 0, 0), 0);
    check("send", send(s[1], "a", 1), 1);
    check("send with fd", send_fd(s[1], "b", 1), 1);
    check("send after it", send(s[1], "c", 1), 1);
    check("recv up to the fd", recv(s[0], sizeof buf, MSG_WAITALL), 2);
    check("its data", buf[0] == 'a' && buf[1] == 'b', 1);
    check("recv the rest", recv(s[0], 1, MSG_WAITALL), 1);

    /* An empty message with a descriptor is not sent. */
    check("empty send with fd", send_fd(s[1], "", 0), 0);
    check("nothing to receive", recv(s[0], sizeof buf, MSG_DONTWAIT), -EAGAIN);

    /* What syzkaller ran: a byte, the empty message, then the sender closes. */
    check("send", send(s[1], "a", 1), 1);
    check("empty send with fd", send_fd(s[1], "", 0), 0);
    close(s[1]);
    check("recv to the end", recv(s[0], sizeof buf, MSG_WAITALL), 1);
    close(s[0]);

    /* Two senders, with SO_PASSCRED. */
    check("socketpair", syscall6(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, (long)s, 0, 0), 0);
    check("SO_PASSCRED", syscall6(SYS_setsockopt, s[0], SOL_SOCKET, SO_PASSCRED, (long)&one, 4, 0), 0);
    check("send", send(s[1], "a", 1), 1);
    long pid = fork();
    if (pid == 0) { send(s[1], "b", 1); exit(0); }
    int st = -1;
    wait4(pid, &st, 0, 0);
    check("recv up to the other sender", recv(s[0], sizeof buf, MSG_WAITALL), 1);
    check("recv the other sender's", recv(s[0], 1, MSG_WAITALL), 1);

    if (fails) return 1;
    print("repro_waitall: ok\n");
    return 0;
}
