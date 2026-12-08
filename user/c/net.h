/* Sockets + a tiny DNS resolver for rust-os user programs (works on Linux too). */
#pragma once
#include "sys.h"

#define SYS_socket 41
#define SYS_connect 42
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_setsockopt 54
#define SYS_bind 49
#define SYS_listen 50
#define SYS_accept 43
#define AF_INET 2
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define IPPROTO_ICMP 1

struct sockaddr_in { unsigned short family, port; unsigned char addr[4]; char zero[8]; };
struct timeval { long tv_sec, tv_usec; };

static inline int socket(int d, int t, int p) { return syscall3(SYS_socket, d, t, p); }
static inline int connect(int fd, const struct sockaddr_in *a) { return syscall3(SYS_connect, fd, a, sizeof *a); }
static inline long sendto(int fd, const void *b, size_t n, const struct sockaddr_in *a) {
    return syscall6(SYS_sendto, fd, (long)b, n, 0, (long)a, a ? sizeof *a : 0);
}
static inline long recvfrom(int fd, void *b, size_t n, struct sockaddr_in *a) {
    int len = sizeof *a;
    return syscall6(SYS_recvfrom, fd, (long)b, n, 0, (long)a, a ? (long)&len : 0);
}
static inline int set_timeout_ms(int fd, long ms) {
    struct timeval tv = { ms / 1000, ms % 1000 * 1000 };
    return syscall6(SYS_setsockopt, fd, 1 /* SOL_SOCKET */, 20 /* SO_RCVTIMEO */, (long)&tv, sizeof tv, 0);
}
static inline int bind(int fd, const struct sockaddr_in *a) { return syscall3(SYS_bind, fd, a, sizeof *a); }
static inline int listen(int fd, int backlog) { return syscall3(SYS_listen, fd, backlog, 0); }
static inline int accept(int fd, struct sockaddr_in *a) {
    unsigned int len = sizeof *a;
    return syscall3(SYS_accept, fd, a, a ? &len : 0);
}
static inline unsigned short htons(unsigned short v) { return (v >> 8) | (v << 8); }

static inline struct sockaddr_in make_addr(const unsigned char ip[4], int port) {
    struct sockaddr_in a = { AF_INET, htons(port), { ip[0], ip[1], ip[2], ip[3] }, { 0 } };
    return a;
}

/* "1.2.3.4" -> ip; returns 0 on success. */
static inline int parse_ip(const char *s, unsigned char ip[4]) {
    for (int i = 0; i < 4; i++) {
        if (*s < '0' || *s > '9') return -1;
        int v = 0;
        while (*s >= '0' && *s <= '9') v = v * 10 + (*s++ - '0');
        if (v > 255 || (i < 3 && *s++ != '.')) return -1;
        ip[i] = v;
    }
    return *s ? -1 : 0;
}

static inline void print_ip(const unsigned char ip[4]) {
    for (int i = 0; i < 4; i++) { print_num(ip[i]); if (i < 3) print("."); }
}

static inline long monotonic_us(void) {
    struct timespec ts;
    clock_gettime(1, &ts);
    return ts.tv_sec * 1000000 + ts.tv_nsec / 1000;
}

/* First "nameserver" in /etc/resolv.conf (rust-os: 10.0.2.3, QEMU's DNS forwarder). */
static inline void nameserver(unsigned char ip[4]) {
    static char buf[1024];
    unsigned char def[4] = {10, 0, 2, 3};
    for (int i = 0; i < 4; i++) ip[i] = def[i];
    int fd = open("/etc/resolv.conf", 0, 0);
    if (fd < 0) return;
    long n = read(fd, buf, sizeof buf - 1);
    close(fd);
    if (n <= 0) return;
    buf[n] = 0;
    for (char *p = buf; *p; ) {
        char *line = p;
        while (*p && *p != '\n') p++;
        if (*p) *p++ = 0;
        const char *k = "nameserver ";
        int j = 0;
        while (k[j] && line[j] == k[j]) j++;
        if (!k[j]) {
            char *v = line + j;
            while (*v == ' ') v++;
            if (parse_ip(v, ip) == 0) return;
        }
    }
    for (int i = 0; i < 4; i++) ip[i] = def[i];
}

/* Resolve a host name to an IPv4 address with a DNS A query over UDP.
 * Returns 0, or a negative errno / -1000 for "no such host". */
static inline int resolve(const char *name, unsigned char ip[4]) {
    if (parse_ip(name, ip) == 0) return 0;
    unsigned char q[300], r[1500], ns[4];
    int n = 0;
    struct timespec t; clock_gettime(1, &t);
    unsigned short id = (unsigned short)(t.tv_nsec ^ getpid());
    q[n++] = id >> 8; q[n++] = id; q[n++] = 1; q[n++] = 0; /* recursion desired */
    q[n++] = 0; q[n++] = 1; for (int i = 0; i < 6; i++) q[n++] = 0;
    for (const char *p = name; *p; ) {
        const char *dot = p;
        while (*dot && *dot != '.') dot++;
        if (dot - p == 0 || dot - p > 63 || n + (dot - p) + 6 > (int)sizeof q) return -22;
        q[n++] = dot - p;
        while (p < dot) q[n++] = *p++;
        if (*p) p++;
    }
    q[n++] = 0; q[n++] = 0; q[n++] = 1; q[n++] = 0; q[n++] = 1; /* type A, class IN */
    nameserver(ns);
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return fd;
    struct sockaddr_in a = make_addr(ns, 53);
    int rc = connect(fd, &a);
    if (rc < 0) { close(fd); return rc; }
    set_timeout_ms(fd, 2000);
    for (int attempt = 0; attempt < 3; attempt++) {
        sendto(fd, q, n, 0);
        long len;
        while ((len = recvfrom(fd, r, sizeof r, 0)) > 0) {
            if (len < 12 || r[0] != (id >> 8 & 0xff) || r[1] != (id & 0xff)) continue;
            close(fd);
            if ((r[3] & 15) == 3) return -1000; /* NXDOMAIN */
            int an = r[6] << 8 | r[7], pos = n; /* answers follow our question */
            for (int i = 0; i < an && pos + 12 <= len; i++) {
                while (pos < len && r[pos] && (r[pos] & 0xC0) != 0xC0) pos += r[pos] + 1;
                pos += (pos < len && r[pos]) ? 2 : 1; /* pointer or root label */
                if (pos + 10 > len) break;
                int type = r[pos] << 8 | r[pos + 1], rdlen = r[pos + 8] << 8 | r[pos + 9];
                pos += 10;
                if (type == 1 && rdlen == 4 && pos + 4 <= len) {
                    for (int k = 0; k < 4; k++) ip[k] = r[pos + k];
                    return 0;
                }
                pos += rdlen; /* e.g. a CNAME: keep looking */
            }
            return -1000;
        }
    }
    close(fd);
    return -110;
}

static inline const char *resolve_error(int rc) { return rc == -1000 ? "Name or service not known" : strerror(rc); }
