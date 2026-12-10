/* AF_UNIX sockets: socketpair (stream, seqpacket, datagram), paths and abstract names,
 * listen/connect/accept across processes, SCM_RIGHTS and SCM_CREDENTIALS, SO_PEERCRED,
 * shutdown and close (EOF, EPIPE), non-blocking calls, poll, FIONREAD, MSG_PEEK and
 * MSG_TRUNC, and /proc/self/ns links. Prints "unixtest: all ok" when every check
 * passes. */
#include "sys.h"

void *memset(void *d, int c, size_t n);

#define SYS_poll 7
#define SYS_readlink 89
#define SYS_socket 41
#define SYS_connect 42
#define SYS_accept4 288
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_sendmsg 46
#define SYS_recvmsg 47
#define SYS_shutdown 48
#define SYS_bind 49
#define SYS_listen 50
#define SYS_getsockname 51
#define SYS_getpeername 52
#define SYS_socketpair 53
#define SYS_setsockopt 54
#define SYS_getsockopt 55

#define AF_UNIX 1
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define SOCK_SEQPACKET 5
#define SOCK_NONBLOCK 04000
#define SOCK_CLOEXEC 02000000
#define SOL_SOCKET 1
#define SO_TYPE 3
#define SO_PASSCRED 16
#define SO_PEERCRED 17
#define SCM_RIGHTS 1
#define SCM_CREDENTIALS 2
#define MSG_PEEK 2
#define MSG_CTRUNC 8
#define MSG_TRUNC 0x20
#define MSG_DONTWAIT 0x40
#define MSG_WAITALL 0x100
#define MSG_NOSIGNAL 0x4000
#define SHUT_WR 1
#define POLLIN 1
#define POLLOUT 4
#define POLLHUP 0x10

#define EAGAIN 11
#define EINVAL 22
#define ENXIO 6
#define EPIPE 32
#define ENOTCONN 107
#define EISCONN 106
#define EADDRINUSE 98
#define ECONNREFUSED 111
#define EPROTOTYPE 91

struct sockaddr_un { unsigned short sun_family; char sun_path[108]; };
struct iovec { void *base; unsigned long len; };
struct msghdr {
    void *name; unsigned namelen; struct iovec *iov; unsigned long iovlen;
    void *control; unsigned long controllen; int flags;
};
struct cmsghdr { unsigned long len; int level, type; };
struct ucred { int pid; unsigned uid, gid; };
struct pollfd { int fd; short events, revents; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("unixtest: FAIL "); print(what); print("\n"); fails++; }
}
static void ok(const char *what) { print("ok "); print(what); print("\n"); }

static long sock(int ty) { return syscall3(SYS_socket, AF_UNIX, ty, 0); }
static long spair(int ty, int sv[2]) { return syscall6(SYS_socketpair, AF_UNIX, ty, 0, (long)sv, 0, 0); }
static int mkaddr(struct sockaddr_un *a, const char *path) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    strcpy(a->sun_path, path);
    return 2 + strlen(path) + 1;
}
/* An abstract name: NUL then `name`. */
static int mkabs(struct sockaddr_un *a, const char *name) {
    memset(a, 0, sizeof *a);
    a->sun_family = AF_UNIX;
    strcpy(a->sun_path + 1, name);
    return 2 + 1 + strlen(name);
}
static long bind_(int s, struct sockaddr_un *a, int len) { return syscall3(SYS_bind, s, a, len); }
static long connect_(int s, struct sockaddr_un *a, int len) { return syscall3(SYS_connect, s, a, len); }
static long accept_(int s, int flags) { return syscall6(SYS_accept4, s, 0, 0, flags, 0, 0); }
static long send_(int s, const void *b, long n, int flags) { return syscall6(SYS_sendto, s, (long)b, n, flags, 0, 0); }
static long recv_(int s, void *b, long n, int flags) { return syscall6(SYS_recvfrom, s, (long)b, n, flags, 0, 0); }
static int memeq(const void *a, const void *b, long n) {
    const char *x = a, *y = b;
    while (n--) if (*x++ != *y++) return 0;
    return 1;
}
static short revents(int fd, short ev) {
    struct pollfd p = { fd, ev, 0 };
    return syscall3(SYS_poll, &p, 1, 0) < 0 ? -1 : p.revents;
}
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }
static int wait_child(long pid) { int st = -1; wait4(pid, &st, 0, 0); return WIFEXITED(st) ? WEXITSTATUS(st) : 100 + WTERMSIG(st); }

static void t_pair_stream(void) {
    int sv[2];
    char b[64];
    check("socketpair stream", spair(SOCK_STREAM, sv) == 0);
    check("write a->b", write(sv[0], "hello", 5) == 5 && write(sv[0], " world", 6) == 6);
    check("stream joins writes", read(sv[1], b, sizeof b) == 11 && memeq(b, "hello world", 11));
    check("write b->a", write(sv[1], "back", 4) == 4);
    check("read a", read(sv[0], b, 2) == 2 && memeq(b, "ba", 2));
    check("rest stays", read(sv[0], b, 10) == 2 && memeq(b, "ck", 2));
    check("empty: EAGAIN with MSG_DONTWAIT", recv_(sv[0], b, 10, MSG_DONTWAIT) == -EAGAIN);
    check("poll: writable only", revents(sv[0], POLLIN | POLLOUT) == POLLOUT);
    write(sv[1], "xyz", 3);
    check("poll: readable", revents(sv[0], POLLIN | POLLOUT) == (POLLIN | POLLOUT));
    int n = -1;
    check("FIONREAD", syscall3(SYS_ioctl, sv[0], 0x541B, &n) == 0 && n == 3);
    check("MSG_PEEK", recv_(sv[0], b, 10, MSG_PEEK) == 3 && recv_(sv[0], b, 10, 0) == 3 && memeq(b, "xyz", 3));
    int t = 0; unsigned tl = 4;
    check("SO_TYPE", syscall6(SYS_getsockopt, sv[0], SOL_SOCKET, SO_TYPE, (long)&t, (long)&tl, 0) == 0 && t == SOCK_STREAM);
    check("shutdown(SHUT_WR)", syscall3(SYS_shutdown, sv[0], SHUT_WR, 0) == 0);
    check("peer sees EOF", read(sv[1], b, 10) == 0);
    check("send after SHUT_WR: EPIPE", send_(sv[0], "x", 1, MSG_NOSIGNAL) == -EPIPE);
    check("other direction still works", write(sv[1], "ok", 2) == 2 && read(sv[0], b, 2) == 2);
    close(sv[1]);
    check("peer closed: EOF", read(sv[0], b, 10) == 0);
    check("peer closed: POLLHUP", revents(sv[0], POLLIN) & POLLHUP);
    close(sv[0]);

    /* EPIPE and SIGPIPE (ignored) after the peer closes. */
    spair(SOCK_STREAM, sv);
    close(sv[1]);
    signal_set(13, 1);
    check("write to closed peer: EPIPE", write(sv[0], "x", 1) == -EPIPE);
    signal_set(13, 0);
    close(sv[0]);

    /* Filling the buffer: non-blocking writes stop with EAGAIN; a blocked writer
     * resumes when a reader in another process drains it. */
    spair(SOCK_STREAM | SOCK_NONBLOCK, sv);
    static char big[65536];
    long total = 0, r;
    while ((r = write(sv[0], big, sizeof big)) > 0) total += r;
    check("full non-blocking: EAGAIN", r == -EAGAIN && total > 0);
    check("full: not writable", !(revents(sv[0], POLLOUT) & POLLOUT));
    long pid = fork();
    if (pid == 0) {
        long got = 0, k;
        sleep_ms(50);
        while (got < total + 65536 && (k = read(sv[1], big, sizeof big)) != 0) { if (k > 0) got += k; else sleep_ms(1); }
        exit(got == total + 65536 ? 0 : 1);
    }
    /* Blocking write from here: clear O_NONBLOCK with fcntl F_SETFL. */
    syscall3(72, sv[0], 4, 0);
    check("blocking write completes once drained", write(sv[0], big, sizeof big) == sizeof big);
    check("reader got everything", wait_child(pid) == 0);
    close(sv[0]); close(sv[1]);
    ok("pair_stream");
}

static void t_pair_msgs(void) {
    int sv[2];
    char b[64];
    check("socketpair seqpacket", spair(SOCK_SEQPACKET, sv) == 0);
    write(sv[0], "one", 3); write(sv[0], "three", 5);
    check("seqpacket keeps boundaries", read(sv[1], b, 64) == 3 && read(sv[1], b, 64) == 5 && memeq(b, "three", 5));
    write(sv[0], "truncated", 9);
    struct iovec iov = { b, 4 };
    struct msghdr m = { 0, 0, &iov, 1, 0, 0, 0 };
    check("short read truncates", syscall3(SYS_recvmsg, sv[1], &m, 0) == 4 && (m.flags & MSG_TRUNC));
    write(sv[0], "", 0);
    check("empty message arrives", read(sv[1], b, 64) == 0);
    close(sv[0]);
    check("seqpacket EOF", read(sv[1], b, 64) == 0);
    close(sv[1]);

    check("socketpair dgram", spair(SOCK_DGRAM, sv) == 0);
    write(sv[0], "a", 1); write(sv[0], "bb", 2);
    check("dgram boundaries", read(sv[1], b, 64) == 1 && read(sv[1], b, 64) == 2);
    write(sv[0], "12345678", 8);
    check("MSG_TRUNC returns full size", recv_(sv[1], b, 3, MSG_TRUNC) == 8);
    close(sv[0]); close(sv[1]);
    ok("pair_msgs");
}

static void t_path(void) {
    struct sockaddr_un a, got;
    char b[64];
    unlink("/tmp/ut.sock");
    int len = mkaddr(&a, "/tmp/ut.sock");
    int l = sock(SOCK_STREAM | SOCK_CLOEXEC);
    check("bind path", bind_(l, &a, len) == 0);
    struct stat st;
    check("bound path is a socket", stat("/tmp/ut.sock", &st) == 0 && (st.st_mode & 0170000) == 0140000);
    check("open() of a socket: ENXIO", open("/tmp/ut.sock", O_RDWR, 0) == -ENXIO);
    int l2 = sock(SOCK_STREAM);
    check("bind same path: EADDRINUSE", bind_(l2, &a, len) == -EADDRINUSE);
    int c0 = sock(SOCK_STREAM);
    check("connect before listen: ECONNREFUSED", connect_(c0, &a, len) == -ECONNREFUSED);
    close(c0); close(l2);
    check("listen", syscall3(SYS_listen, l, 4, 0) == 0);
    int dg = sock(SOCK_DGRAM);
    check("wrong type: EPROTOTYPE", connect_(dg, &a, len) == -EPROTOTYPE);
    close(dg);
    unsigned gl = sizeof got;
    check("getsockname", syscall3(SYS_getsockname, l, &got, &gl) == 0 && gl == (unsigned)len && streq(got.sun_path, "/tmp/ut.sock"));

    /* A client in another process; the server's accept blocks until it connects. */
    long pid = fork();
    if (pid == 0) {
        sleep_ms(30);
        int c = sock(SOCK_STREAM);
        if (connect_(c, &a, len) != 0) exit(1);
        if (connect_(c, &a, len) != -EISCONN) exit(2);
        struct sockaddr_un p; unsigned pl = sizeof p;
        if (syscall3(SYS_getpeername, c, &p, &pl) != 0 || !streq(p.sun_path, "/tmp/ut.sock")) exit(3);
        if (write(c, "ping", 4) != 4) exit(4);
        char r[8];
        if (read(c, r, 8) != 4 || !memeq(r, "pong", 4)) exit(5);
        exit(0);
    }
    int s = accept_(l, SOCK_CLOEXEC);
    check("accept", s >= 0);
    struct ucred cr = { -1, 1, 1 }; unsigned crl = sizeof cr;
    check("SO_PEERCRED is the client", syscall6(SYS_getsockopt, s, SOL_SOCKET, SO_PEERCRED, (long)&cr, (long)&crl, 0) == 0 && cr.pid == pid && cr.uid == 0);
    check("server reads", read(s, b, 8) == 4 && memeq(b, "ping", 4));
    check("server writes", write(s, "pong", 4) == 4);
    check("client ok", wait_child(pid) == 0);
    check("client gone: EOF", read(s, b, 8) == 0);
    close(s);

    /* Connections queue before accept: clients may write first. */
    int c1 = sock(SOCK_STREAM | SOCK_NONBLOCK);
    check("non-blocking connect to listener", connect_(c1, &a, len) == 0);
    check("write before accept", write(c1, "early", 5) == 5);
    check("listener readable", revents(l, POLLIN) & POLLIN);
    s = accept_(l, SOCK_NONBLOCK);
    check("accept queued", s >= 0 && read(s, b, 8) == 5);
    close(s); close(c1);
    close(l);
    int c2 = sock(SOCK_STREAM);
    check("listener closed: ECONNREFUSED", connect_(c2, &a, len) == -ECONNREFUSED);
    close(c2);
    unlink("/tmp/ut.sock");
    check("connect to missing path: ENOENT", connect_(sock(SOCK_SEQPACKET | SOCK_CLOEXEC), &a, len) == -ENOENT);
    ok("path");
}

static void t_abstract_dgram(void) {
    struct sockaddr_un a, from;
    char b[64];
    int len = mkabs(&a, "unixtest-abs");
    int srv = sock(SOCK_DGRAM);
    check("bind abstract", bind_(srv, &a, len) == 0);
    struct stat st;
    check("abstract name is not a file", stat("unixtest-abs", &st) != 0);
    int cli = sock(SOCK_DGRAM);
    memset(&from, 0, sizeof from);
    from.sun_family = AF_UNIX;
    check("autobind", bind_(cli, &from, 2) == 0);
    unsigned fl = sizeof from;
    syscall3(SYS_getsockname, cli, &from, &fl);
    check("autobound abstract name", fl == 8 && from.sun_path[0] == 0);
    check("sendto abstract", syscall6(SYS_sendto, cli, (long)"dg1", 3, 0, (long)&a, len) == 3);
    struct sockaddr_un src; unsigned sl = sizeof src;
    check("recvfrom", syscall6(SYS_recvfrom, srv, (long)b, 64, 0, (long)&src, (long)&sl) == 3 && memeq(b, "dg1", 3));
    check("recvfrom gives the sender", sl == fl && memeq(&src, &from, fl));
    check("reply to the sender's address", syscall6(SYS_sendto, srv, (long)"re", 2, 0, (long)&src, sl) == 2 && read(cli, b, 64) == 2);
    int c3 = sock(SOCK_DGRAM);
    check("send unconnected: ENOTCONN", write(c3, "x", 1) == -ENOTCONN);
    check("connect dgram", connect_(c3, &a, len) == 0 && write(c3, "dg2", 3) == 3);
    check("dgram via connect", read(srv, b, 64) == 3 && memeq(b, "dg2", 3));
    close(srv);
    check("destination gone: ECONNREFUSED", write(c3, "x", 1) == -ECONNREFUSED);
    close(c3); close(cli);
    int s2 = sock(SOCK_DGRAM);
    check("abstract name free after close", bind_(s2, &a, len) == 0);
    close(s2);
    ok("abstract_dgram");
}

/* Pass a pipe's write end over a socket; the receiver writes through it. */
static void t_rights(void) {
    int sv[2], p[2];
    spair(SOCK_STREAM, sv);
    pipe(p);
    char cbuf[64];
    memset(cbuf, 0, sizeof cbuf);
    struct cmsghdr *c = (struct cmsghdr *)cbuf;
    c->len = 16 + 4; c->level = SOL_SOCKET; c->type = SCM_RIGHTS;
    *(int *)(cbuf + 16) = p[1];
    struct iovec iov = { "F", 1 };
    struct msghdr m = { 0, 0, &iov, 1, cbuf, 24, 0 };
    check("sendmsg SCM_RIGHTS", syscall3(SYS_sendmsg, sv[0], &m, 0) == 1);
    close(p[1]);
    long pid = fork();
    if (pid == 0) {
        char r[4], cb[64];
        struct iovec io = { r, 4 };
        struct msghdr mm = { 0, 0, &io, 1, cb, sizeof cb, 0 };
        if (syscall3(SYS_recvmsg, sv[1], &mm, 0x40000000 /* MSG_CMSG_CLOEXEC */) != 1) exit(1);
        struct cmsghdr *h = (struct cmsghdr *)cb;
        if (mm.controllen < 20 || h->level != SOL_SOCKET || h->type != SCM_RIGHTS || h->len != 20) exit(2);
        int fd = *(int *)(cb + 16);
        if (write(fd, "via passed fd", 13) != 13) exit(3);
        exit(0);
    }
    check("receiver used the fd", wait_child(pid) == 0);
    char b[32];
    check("data came through the passed pipe", read(p[0], b, 32) == 13 && memeq(b, "via passed fd", 13));
    check("pipe EOF: every write end closed", read(p[0], b, 32) == 0);

    /* No room for the files: MSG_CTRUNC, and they are closed. */
    int p2[2];
    pipe(p2);
    *(int *)(cbuf + 16) = p2[1];
    m.controllen = 24;
    syscall3(SYS_sendmsg, sv[0], &m, 0);
    close(p2[1]);
    struct msghdr m2 = { 0, 0, &iov, 1, 0, 0, 0 };
    char one;
    iov.base = &one;
    check("recvmsg without control: MSG_CTRUNC", syscall3(SYS_recvmsg, sv[1], &m2, 0) == 1 && (m2.flags & MSG_CTRUNC));
    check("dropped file was closed", read(p2[0], b, 4) == 0);
    close(p2[0]); close(p[0]);

    /* Credentials. */
    int on = 1;
    check("SO_PASSCRED", syscall6(SYS_setsockopt, sv[1], SOL_SOCKET, SO_PASSCRED, (long)&on, 4, 0) == 0);
    write(sv[0], "c", 1);
    char cb2[64];
    struct iovec io2 = { &one, 1 };
    struct msghdr m3 = { 0, 0, &io2, 1, cb2, sizeof cb2, 0 };
    check("recvmsg with credentials", syscall3(SYS_recvmsg, sv[1], &m3, 0) == 1);
    struct cmsghdr *h = (struct cmsghdr *)cb2;
    struct ucred *u = (struct ucred *)(cb2 + 16);
    check("SCM_CREDENTIALS", m3.controllen >= 28 && h->type == SCM_CREDENTIALS && u->pid == getpid());
    close(sv[0]); close(sv[1]);
    ok("rights");
}

static void t_ns(void) {
    struct stat a, b;
    char buf[64];
    check("stat /proc/self/ns/pid", stat("/proc/self/ns/pid", &a) == 0 && a.st_ino == 4026531836UL);
    /* A child looks at its parent's: the same namespace inode. */
    char path[48] = "/proc/";
    long pp = getpid(); char num[24]; int i = 23; num[i] = 0;
    do { num[--i] = '0' + pp % 10; pp /= 10; } while (pp);
    strcat(path, num + i); strcat(path, "/ns/pid");
    long pid = fork();
    if (pid == 0) {
        struct stat c;
        exit(stat(path, &b) == 0 && stat("/proc/self/ns/pid", &c) == 0 && b.st_ino == c.st_ino && b.st_dev == c.st_dev ? 0 : 1);
    }
    check("child's namespace is its parent's", wait_child(pid) == 0);
    long n = syscall3(SYS_readlink, "/proc/self/ns/pid", buf, sizeof buf);
    check("readlink ns/pid", n == 16 && memeq(buf, "pid:[4026531836]", 16));
    ok("ns");
}

int main(void) {
    t_pair_stream();
    t_pair_msgs();
    t_path();
    t_abstract_dgram();
    t_rights();
    t_ns();
    if (fails) { print("unixtest: "); print_num(fails); print(" failures\n"); return 1; }
    print("unixtest: all ok\n");
    return 0;
}
