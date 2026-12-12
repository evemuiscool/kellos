/* TCP over IPv6 loopback and the socket-level TCP features: half-close with
 * shutdown(SHUT_WR) both ways, SHUT_RD, ENOTCONN, keepalive options, TCP_INFO (state,
 * SACK and window scaling negotiated), a non-blocking connect, and an IPv4 client
 * reaching an IPv6 listener as ::ffff:127.0.0.1; an IPv6 datagram socket reconnected from
 * ::1 to 127.0.0.1 gets a v4-mapped source. Prints "tcp6 ok" on success. */
#include "sys.h"
#include "net.h"

#define AF_INET6 10
#define SYS_shutdown 48
#define SYS_getsockopt 55
#define SYS_getsockname 51
#define SYS_poll 7
#define SOL_SOCKET 1
#define SOL_TCP 6
#define SO_KEEPALIVE 9
#define SO_ERROR 4
#define TCP_KEEPIDLE 4
#define TCP_KEEPINTVL 5
#define TCP_KEEPCNT 6
#define TCP_INFO 11
#define SOCK_NONBLOCK 04000
#define PORT 7780

struct sockaddr_in6 { unsigned short family, port; unsigned int flow; unsigned char addr[16]; unsigned int scope; };
struct pollfd { int fd; short events, revents; };

static struct sockaddr_in6 addr6(const unsigned char a[16], int port) {
    struct sockaddr_in6 s = { AF_INET6, htons(port), 0, { 0 }, 0 };
    for (int i = 0; i < 16; i++) s.addr[i] = a[i];
    return s;
}
static const unsigned char ANY[16] = { 0 };
static const unsigned char LOOP[16] = { 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1 };

static int fail(const char *what, long r) { print("tcp6test: "); print(what); print(" ("); print_num(r); print(")\n"); return 1; }
static int setopt(int fd, int level, int opt, int v) { return syscall6(SYS_setsockopt, fd, level, opt, (long)&v, sizeof v, 0); }
static int getopt_int(int fd, int level, int opt) {
    int v = -1; unsigned int len = sizeof v;
    long r = syscall6(SYS_getsockopt, fd, level, opt, (long)&v, (long)&len, 0);
    return r < 0 ? (int)r : v;
}
static int shutdown(int fd, int how) { return syscall3(SYS_shutdown, fd, how, 0); }

static int read_all(int fd, char *buf, int max) {
    int n = 0;
    for (;;) {
        long r = read(fd, buf + n, max - n);
        if (r < 0) return (int)r;
        if (r == 0) return n;
        n += r;
    }
}

static int streq_n(const char *a, const char *b, int n) { for (int i = 0; i < n; i++) if (a[i] != b[i]) return 0; return 1; }

int main(void) {
    int ls = socket(AF_INET6, SOCK_STREAM, 0);
    if (ls < 0) return fail("socket(AF_INET6)", ls);
    setopt(ls, SOL_SOCKET, 2 /* SO_REUSEADDR */, 1);
    struct sockaddr_in6 a = addr6(ANY, PORT);
    long r = syscall3(SYS_bind, ls, &a, sizeof a);
    if (r < 0) return fail("bind [::]", r);
    if ((r = listen(ls, 4)) < 0) return fail("listen", r);

    /* 1. Half-close both ways, TCP_INFO, keepalive options. */
    long pid = fork();
    if (pid == 0) {
        close(ls);
        int fd = socket(AF_INET6, SOCK_STREAM, 0);
        struct sockaddr_in6 to = addr6(LOOP, PORT);
        if ((r = syscall3(SYS_connect, fd, &to, sizeof to)) < 0) exit(fail("connect [::1]", r));
        unsigned char info[104] = { 0 }; unsigned int len = sizeof info;
        if ((r = syscall6(SYS_getsockopt, fd, SOL_TCP, TCP_INFO, (long)info, (long)&len, 0)) < 0) exit(fail("TCP_INFO", r));
        if (info[0] != 1) exit(fail("TCP_INFO state not ESTABLISHED", info[0]));
        if ((info[5] & 6) != 6) exit(fail("SACK/window scaling not negotiated", info[5]));
        if (setopt(fd, SOL_SOCKET, SO_KEEPALIVE, 1) < 0 || setopt(fd, SOL_TCP, TCP_KEEPIDLE, 30) < 0
            || setopt(fd, SOL_TCP, TCP_KEEPINTVL, 5) < 0 || setopt(fd, SOL_TCP, TCP_KEEPCNT, 3) < 0) exit(fail("keepalive options", -1));
        if (getopt_int(fd, SOL_SOCKET, SO_KEEPALIVE) != 1 || getopt_int(fd, SOL_TCP, TCP_KEEPIDLE) != 30
            || getopt_int(fd, SOL_TCP, TCP_KEEPCNT) != 3) exit(fail("keepalive options read back", -1));
        write(fd, "hello", 5);
        if ((r = shutdown(fd, 1 /* SHUT_WR */)) < 0) exit(fail("shutdown(SHUT_WR)", r));
        if ((r = syscall6(SYS_sendto, fd, (long)"x", 1, 0x4000 /* MSG_NOSIGNAL */, 0, 0)) != -32) exit(fail("send after SHUT_WR should be EPIPE", r));
        char buf[64];
        int n = read_all(fd, buf, sizeof buf);
        if (n != 3 || !streq_n(buf, "bye", 3)) exit(fail("client: reply after half-close", n));
        close(fd);
        exit(0);
    }
    unsigned char peer[28]; unsigned int plen = sizeof peer;
    int c = syscall3(SYS_accept, ls, peer, &plen);
    if (c < 0) return fail("accept", c);
    char buf[64];
    int n = read_all(c, buf, sizeof buf); /* ends at the client's FIN */
    if (n != 5 || !streq_n(buf, "hello", 5)) return fail("server: data then EOF", n);
    write(c, "bye", 3);
    shutdown(c, 1);
    close(c);
    int st;
    wait4(pid, &st, 0, 0);
    if ((st & 0x7f) != 0 || WEXITSTATUS(st) != 0) return fail("client of the half-close round", st);
    print("half-close ok\n");

    /* 2. SHUT_RD: reads return EOF at once. ENOTCONN on an unconnected socket. */
    int u = socket(AF_INET6, SOCK_STREAM, 0);
    if ((r = shutdown(u, 2)) != -107) return fail("shutdown unconnected should be ENOTCONN", r);
    close(u);
    pid = fork();
    if (pid == 0) {
        close(ls);
        int fd = socket(AF_INET6, SOCK_STREAM, 0);
        struct sockaddr_in6 to = addr6(LOOP, PORT);
        if (syscall3(SYS_connect, fd, &to, sizeof to) < 0) exit(1);
        char b;
        long k = read(fd, &b, 1); /* the server never writes: blocks until it closes */
        close(fd);
        exit(k == 0 ? 0 : 1);
    }
    c = syscall3(SYS_accept, ls, peer, &plen);
    if ((r = shutdown(c, 0 /* SHUT_RD */)) < 0) return fail("shutdown(SHUT_RD)", r);
    char b;
    if ((r = read(c, &b, 1)) != 0) return fail("read after SHUT_RD should be EOF", r);
    close(c);
    wait4(pid, &st, 0, 0);
    if ((st & 0x7f) != 0 || WEXITSTATUS(st) != 0) return fail("client of the SHUT_RD round", st);
    print("shut_rd ok\n");

    /* 3. Non-blocking connect from an IPv4 socket to the IPv6 listener. */
    int nb = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    const unsigned char lo4[4] = { 127, 0, 0, 1 };
    struct sockaddr_in a4 = make_addr(lo4, PORT);
    r = connect(nb, &a4);
    if (r != -115 && r != 0) return fail("non-blocking connect should be EINPROGRESS", r);
    struct pollfd p = { nb, 4 /* POLLOUT */, 0 };
    if ((r = syscall3(SYS_poll, &p, 1, 5000)) != 1) return fail("poll for the connection", r);
    if ((r = getopt_int(nb, SOL_SOCKET, SO_ERROR)) != 0) return fail("SO_ERROR after connect", r);
    c = syscall3(SYS_accept, ls, peer, &plen);
    if (c < 0) return fail("accept v4", c);
    /* The peer is IPv4-mapped: ::ffff:127.0.0.1 */
    if (!(peer[18] == 0xff && peer[19] == 0xff && peer[20] == 127 && peer[23] == 1)) return fail("peer not ::ffff:127.0.0.1", peer[20]);
    close(c);
    close(nb);
    close(ls);

    /* 4. One AF_INET6 datagram socket connected to ::1, dissolved (AF_UNSPEC), then
     * connected to 127.0.0.1: the source connect chose for ::1 is forgotten, and the
     * new one is ::ffff:127.0.0.1 (glibc's getaddrinfo asserts exactly this). */
    int ud = socket(AF_INET6, SOCK_DGRAM, 0);
    struct sockaddr_in6 u6 = addr6(LOOP, 53);
    if ((r = syscall3(SYS_connect, ud, &u6, sizeof u6)) != 0) return fail("udp6 connect ::1", r);
    unsigned char sn[28]; unsigned int snl = sizeof sn;
    if ((r = syscall3(SYS_getsockname, ud, sn, &snl)) != 0 || sn[23] != 1 || sn[18] != 0) return fail("udp6 source ::1", r);
    unsigned short unspec = 0;
    if ((r = syscall3(SYS_connect, ud, &unspec, sizeof unspec)) != 0) return fail("udp6 dissolve", r);
    struct sockaddr_in u4 = make_addr(lo4, 53);
    if ((r = syscall3(SYS_connect, ud, &u4, sizeof u4)) != 0) return fail("udp6 connect 127.0.0.1", r);
    snl = sizeof sn;
    if ((r = syscall3(SYS_getsockname, ud, sn, &snl)) != 0) return fail("udp6 getsockname", r);
    if (!(sn[0] == AF_INET6 && sn[18] == 0xff && sn[19] == 0xff && sn[20] == 127 && sn[23] == 1)) return fail("udp6 source not ::ffff:127.0.0.1", sn[20]);
    close(ud);
    print("tcp6 ok\n");
    return 0;
}
