/* Network namespaces, as an unprivileged user (root becomes uid and gid 1000 first): what
 * needs which capability, that a new namespace has a `lo` that is down and ports and
 * abstract socket names of its own, that a socket stays where it was made, setns, and
 * two namespaces joined by a veth pair. Runs on Linux too. */
#include "sys.h"

#define SYS_poll 7
#define SYS_socket 41
#define SYS_connect 42
#define SYS_accept 43
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_bind 49
#define SYS_listen 50
#define SYS_clone 56
#define SYS_readlink 89
#define SYS_setgroups 116
#define SYS_setresuid 117
#define SYS_setresgid 119
#define SYS_unshare 272
#define SYS_setns 308
enum { EPERM = 1, EACCES = 13, EEXIST = 17, ENODEV = 19, EINVAL = 22, EADDRINUSE = 98, EADDRNOTAVAIL = 99, ENETUNREACH = 101, ECONNREFUSED = 111, SIGCHLD = 17 };
enum { NEWUSER = 0x10000000, NEWPID = 0x20000000, NEWNET = 0x40000000 };
enum { UNIX = 1, INET = 2, NETLINK = 16, PACKET = 17, STREAM = 1, DGRAM = 2, RAW = 3 };
#define LO 0x7f000001u
#define P "/tmp/netnstest.sock"

static int fails;
static void check(const char *what, long got, long want) {
    if (got == want) return;
    print("FAIL "); print(what); print(": got "); print_num(got); print(", want "); print_num(want); print("\n");
    fails++;
}
static void copy(void *d, const void *s, int n) { char *a = d; const char *b = s; while (n--) *a++ = *b++; }
static long unshare(long f) { return syscall3(SYS_unshare, f, 0, 0); }
static long clone(long f) { return syscall6(SYS_clone, f | SIGCHLD, 0, 0, 0, 0, 0); }
static long put(const char *p, const char *s) { int fd = open(p, O_WRONLY, 0); if (fd < 0) return fd; long r = write(fd, s, strlen(s)); close(fd); return r < 0 ? r : 0; }
static char buf[16384];
static const char *get(const char *p) {
    int fd = open(p, O_RDONLY, 0), n = 0, r;
    buf[0] = 0;
    if (fd < 0) return buf;
    while (n < (int)sizeof buf - 1 && (r = read(fd, buf + n, sizeof buf - 1 - n)) > 0) n += r;
    buf[n] = 0; close(fd); return buf;
}
static int count(const char *h, const char *n) {
    int k = 0;
    for (; *h; h++) { const char *a = h, *b = n; while (*b && *a == *b) a++, b++; k += !*b; }
    return k;
}
static int reap(long pid) { int st = -1; wait4(pid, &st, 0, 0); return st; }
static void nap(int ms) { long t[2] = { ms / 1000, ms % 1000 * 1000000L }; syscall3(SYS_nanosleep, t, 0, 0); }
#define IN_CHILD(name, ...) do { long p_ = fork(); if (p_ == 0) { fails = 0; __VA_ARGS__; exit(fails ? 1 : 0); } check(name, reap(p_), 0); } while (0)
/* Within two seconds: links and namespaces come and go a little later on Linux. */
#define SOON(name, cond) do { int k_ = 0; while (!(cond) && k_++ < 200) nap(10); check(name, !!(cond), 1); } while (0)

static void become_root(void) {
    put("/proc/self/setgroups", "deny");
    check("uid_map", put("/proc/self/uid_map", "0 1000 1\n"), 0);
    check("gid_map", put("/proc/self/gid_map", "0 1000 1\n"), 0);
}
static void ns_name(char *b, const char *p) { long n = syscall3(SYS_readlink, p, b, 63); b[n > 0 ? n : 0] = 0; }

/* ---- sockets ---- */
struct sin { unsigned short family, port; unsigned addr; char zero[8]; };
static unsigned be32(unsigned v) { return __builtin_bswap32(v); }
static struct sin sin(unsigned ip, int port) { struct sin a = { INET, __builtin_bswap16(port), be32(ip), {0} }; return a; }
static int sock(int f, int t) { return syscall3(SYS_socket, f, t, 0); }
static long binds(int s, unsigned ip, int port) { struct sin a = sin(ip, port); return syscall3(SYS_bind, s, &a, sizeof a); }
static long connects(int s, unsigned ip, int port) { struct sin a = sin(ip, port); return syscall3(SYS_connect, s, &a, sizeof a); }
static long sends(int s, const char *m, unsigned ip, int port) { struct sin a = sin(ip, port); return syscall6(SYS_sendto, s, (long)m, strlen(m), 0, (long)&a, sizeof a); }
static long waits(int s, int ms) { struct { int fd; short ev, rev; } p = { s, 1, 0 }; return syscall3(SYS_poll, &p, 1, ms); }
struct un { unsigned short family; char path[40]; };
static long named(long nr, int s, const char *path, int len) { struct un a = { UNIX, {0} }; copy(a.path, path, len); return syscall3(nr, s, &a, 2 + len); }

/* ---- interfaces ---- */
struct ifreq { char name[16]; union { struct sin a; short flags; int n; char pad[24]; } u; };
static long ifr(long cmd, const char *name, struct ifreq *r) {
    int s = sock(INET, DGRAM); strcpy(r->name, name);
    long e = syscall3(SYS_ioctl, s, cmd, r); close(s); return e;
}
static long flags(const char *name) { struct ifreq r = {0}; long e = ifr(0x8913, name, &r); return e < 0 ? e : (unsigned short)r.u.flags; }
static long set_up(const char *name, int up) { struct ifreq r = {0}; long f = flags(name); r.u.flags = up ? f | 1 : f & ~1; return ifr(0x8914, name, &r); }
static long set_ip(const char *name, unsigned ip) { struct ifreq r = {0}; r.u.a = sin(ip, 0); long e = ifr(0x8916, name, &r); r.u.a = sin(0xffffff00, 0); return e ? e : ifr(0x891c, name, &r); }
static int running(const char *n) { return (flags(n) & 0x41) == 0x41; }

/* ---- rtnetlink ---- */
static char msg[1024]; static int end;
static void word(unsigned v) { copy(msg + end, &v, 4); end += 4; }
static int attr(int ty, const void *v, int n) { int at = end; word((4 + n) | ty << 16); copy(msg + end, v, n); end += (n + 3) & ~3; return at; }
static void close_attr(int at) { unsigned short n = end - at; copy(msg + at, &n, 2); }
static void link_info(int index) { word(0); word(index); word(0); word(0); }
static void begin(int ty, int fl, int index) { end = 0; word(0); word(ty | (fl | 5) << 16); word(1); word(0); link_info(index); }
static void name_attr(const char *n) { attr(3, n, strlen(n) + 1); }
/* Send the message and return its acknowledgement. */
static long talk(int s) {
    int r[256]; copy(msg, &end, 4);
    long n = syscall6(SYS_sendto, s, (long)msg, end, 0, 0, 0);
    if (n < 0) return n;
    n = read(s, r, sizeof r);
    return n < 20 ? -1000 : r[4];
}
static long rtnl(void) { int s = sock(NETLINK, RAW); long r = talk(s); close(s); return r; }
static void veth(const char *a, const char *b) {
    begin(16, 0x600, 0); name_attr(a);
    int info = attr(18, 0, 0); attr(1, "veth", 4);
    int data = attr(2, 0, 0), peer = attr(1, 0, 0); link_info(0); name_attr(b);
    close_attr(peer); close_attr(data); close_attr(info);
}
static long move(const char *n, int by, int to) { begin(16, 0, 0); name_attr(n); attr(by, &to, 4); return rtnl(); }
static long del(const char *n) { begin(17, 0, 0); name_attr(n); return rtnl(); }

static void capabilities(void) {
    check("unshare without any", unshare(NEWNET), -EPERM);
    check("raw", sock(INET, RAW) == -EPERM || syscall3(SYS_socket, INET, RAW, 1) == -EPERM, 1);
    check("packet", sock(PACKET, RAW), -EPERM);
    check("low port", binds(sock(INET, STREAM), LO, 81), -EACCES);
    check("lo down", set_up("lo", 0), -EPERM);
    begin(16, 0, 1);
    check("netlink", rtnl(), -EPERM);
    int before = sock(NETLINK, RAW);
    /* Those of a user namespace don't count for the network it is in. */
    check("user ns", unshare(NEWUSER), 0); become_root();
    check("raw in user ns", syscall3(SYS_socket, INET, RAW, 1), -EPERM);
    check("lo down in user ns", set_up("lo", 0), -EPERM);
    check("low port in user ns", binds(sock(INET, STREAM), LO, 81), -EACCES);
    check("own net ns", unshare(NEWNET), 0);
    check("raw in own", syscall3(SYS_socket, INET, RAW, 1) >= 0, 1);
    check("packet in own", sock(PACKET, RAW) >= 0, 1);
    begin(16, 0, 1);
    check("an old netlink socket", talk(before), -EPERM);
}

static void isolated(void) {
    char was[64], now[64]; ns_name(was, "/proc/self/ns/net");
    int old = open("/proc/self/ns/net", O_RDONLY, 0), udp = sock(INET, DGRAM), un = sock(UNIX, STREAM), path = sock(UNIX, STREAM);
    check("bind outside", binds(udp, LO, 7117), 0);
    unlink(P);
    check("abstract outside", named(SYS_bind, un, "\0netnstest", 10), 0); syscall3(SYS_listen, un, 1, 0);
    check("path outside", named(SYS_bind, path, P, sizeof P), 0); syscall3(SYS_listen, path, 1, 0);
    check("unshare", unshare(NEWUSER | NEWNET), 0); become_root();
    ns_name(now, "/proc/self/ns/net");
    check("another namespace", count(was, "net:[") == 1 && count(now, "net:[") == 1 && !streq(was, now), 1);
    check("only lo", count(get("/proc/net/dev"), ":") == 1 && count(buf, "lo:") == 1, 1);
    check("not the parent's", count(get("/proc/net/dev"), "\n") < 4, 1);
    /* lo is down. */
    check("lo is down", flags("lo") & 1, 0);
    check("connect", connects(sock(INET, STREAM), LO, 7118), -ENETUNREACH);
    check("send", sends(sock(INET, DGRAM), "x", LO, 7117), -ENETUNREACH);
    check("elsewhere", connects(sock(INET, DGRAM), 0x0a000202, 53), -ENETUNREACH);
    int early = sock(INET, DGRAM);
    check("bind before lo was ever up", binds(early, LO, 7117), 0);
    close(early);
    /* Up, it has its address, and the ports are free. */
    check("lo up", set_up("lo", 1), 0);
    int in = sock(INET, DGRAM);
    check("the same port", binds(in, LO, 7117), 0);
    check("a low port", binds(sock(INET, STREAM), LO, 80), 0);
    check("send to it", sends(sock(INET, DGRAM), "hi", LO, 7117), 2);
    check("arrives here", waits(in, 2000), 1);
    check("not there", waits(udp, 50), 0);
    check("refused", connects(sock(INET, STREAM), LO, 7119), -ECONNREFUSED);
    /* The old socket still belongs outside. */
    check("old socket", sends(udp, "out", LO, 7117), 3);
    check("arrives outside", waits(udp, 2000), 1);
    /* Abstract names are each namespace's own, paths aren't. */
    check("abstract name", named(SYS_connect, sock(UNIX, STREAM), "\0netnstest", 10), -ECONNREFUSED);
    check("free here", named(SYS_bind, sock(UNIX, STREAM), "\0netnstest", 10), 0);
    check("path", named(SYS_connect, sock(UNIX, STREAM), P, sizeof P), 0);
    check("/proc/net/unix", count(get("/proc/net/unix"), "@netnstest"), 1);
    IN_CHILD("inherited", { char n[64]; ns_name(n, "/proc/self/ns/net"); check("same", streq(n, now), 1); });
    check("no way back", syscall3(SYS_setns, old, NEWNET, 0), -EPERM);
    check("wrong kind", syscall3(SYS_setns, old, NEWPID, 0), -EINVAL);
    unlink(P);
}

/* All of Chromium's at once. */
static void at_once(void) {
    long pid = clone(NEWUSER | NEWPID | NEWNET);
    if (pid == 0) exit(getpid() == 1 && (flags("lo") & 1) == 0 && connects(sock(INET, STREAM), LO, 1) == -ENETUNREACH ? 0 : 1);
    check("clone", reap(pid), 0);
}

#define A 0x0a090001u
#define B 0x0a090002u
static void pair(void) {
    int a[2], b[2]; char c, m[16];
    check("unshare", unshare(NEWUSER | NEWNET), 0); become_root();
    veth("v0", "v1");
    long r = rtnl();
    if (r == -95) { print("(no veth in this kernel)\n"); return; }
    check("add", r, 0);
    veth("v0", "v2"); check("name taken", rtnl(), -EEXIST);
    check("no v2 left", flags("v2"), -ENODEV);
    check("lo stays", move("lo", 19, getpid()), -EINVAL); /* even where it is */
    check("v0 stays", move("v0", 19, getpid()), 0);
    pipe(a); pipe(b);
    long pid = fork();
    if (pid == 0) {
        fails = 0;
        check("child unshare", unshare(NEWNET), 0);
        write(b[1], "x", 1); read(a[0], &c, 1);
        check("v1 is here, down", flags("v1") & 1, 0);
        check("child ip", set_ip("v1", B), 0); set_up("v1", 1); set_up("lo", 1);
        int l = sock(INET, STREAM), u = sock(INET, DGRAM);
        check("listen", binds(l, 0, 80), 0); syscall3(SYS_listen, l, 5, 0); binds(u, B, 53);
        write(b[1], "x", 1);
        int s = syscall3(SYS_accept, l, 0, 0);
        check("request", read(s, m, sizeof m), 4); write(s, "world", 5); close(s);
        check("datagram", waits(u, 5000), 1);
        read(a[0], &c, 1);
        exit(fails ? 1 : 0);
    }
    read(b[0], &c, 1);
    check("lo can't", move("lo", 19, pid), -EINVAL);
    check("move", move("v1", 19, pid), 0);
    check("gone from here", flags("v1"), -ENODEV);
    check("ip", set_ip("v0", A), 0); check("up", set_up("v0", 1), 0);
    write(a[1], "x", 1); read(b[0], &c, 1);
    SOON("link", running("v0"));
    int s = sock(INET, STREAM);
    check("connect", connects(s, B, 80), 0); write(s, "GET\n", 4);
    check("reply", read(s, m, sizeof m), 5); close(s);
    check("send", sends(sock(INET, DGRAM), "q", B, 53), 1);
    /* A process can go there and come back, both being its. */
    char p[32] = "/proc/", d[24]; int k = 0, e = 6;
    for (long v = pid; v; v /= 10) d[k++] = '0' + v % 10;
    while (k) p[e++] = d[--k];
    strcpy(p + e, "/net/dev");
    check("/proc/pid/net", count(get(p), "v1:"), 1);
    strcpy(p + e, "/ns/net");
    int there = open(p, O_RDONLY, 0), here = open("/proc/self/ns/net", O_RDONLY, 0);
    check("setns", syscall3(SYS_setns, there, NEWNET, 0), 0);
    check("v1 seen", running("v1"), 1); check("v0 not", flags("v0"), -ENODEV);
    int left = sock(INET, DGRAM);
    check("and back", syscall3(SYS_setns, here, 0, 0), 0);
    check("a socket of theirs", binds(left, B, 54), 0);
    close(left); close(there);
    /* The other end goes with its namespace. */
    write(a[1], "x", 1); check("child", reap(pid), 0);
    SOON("v0 went too", flags("v0") == -ENODEV);
    veth("v0", "v1"); check("again", rtnl(), 0);
    check("delete", del("v1"), 0);
    check("both", flags("v0"), -ENODEV);
    check("lo can't be deleted", del("lo"), -95);
}

int main(void) {
    if (getuid() == 0) {
        syscall3(SYS_setgroups, 0, 0, 0); syscall3(SYS_setresgid, 1000, 1000, 1000); syscall3(SYS_setresuid, 1000, 1000, 1000);
    }
    IN_CHILD("capabilities", capabilities());
    IN_CHILD("isolated", isolated());
    at_once();
    IN_CHILD("pair", pair());
    if (!fails) print("netnstest: ok\n");
    return fails ? 1 : 0;
}
