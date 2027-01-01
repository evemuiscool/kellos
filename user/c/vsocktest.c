/* AF_VSOCK against a program on the host (tools/virtio-host.py):
 *   vsocktest connect PORT BYTES   send BYTES to host port PORT, read them back in capitals
 *   vsocktest listen PORT          accept one connection, echo it until its end
 *   vsocktest refused PORT         nobody listens there
 */
#include "sys.h"
#define SYS_socket 41
#define SYS_connect 42
#define SYS_accept 43
#define SYS_shutdown 48
#define SYS_bind 49
#define SYS_listen 50
#define SYS_getpeername 52
#define SYS_poll_ 7
struct addr { unsigned short family, zero; unsigned port, cid; unsigned char flags, pad[3]; };
struct pollfd_ { int fd; short events, revents; };

static long num(const char *s) { long n = 0; while (*s >= '0' && *s <= '9') n = n * 10 + *s++ - '0'; return n; }
static int fail(const char *what, long r) { print("vsocktest: "); print(what); print(" "); print_num(r); print("\n"); return 1; }
static unsigned char pat(long i) { return 'a' + i * 7 % 23; }

int main(int argc, char **argv) {
    if (argc < 3) return 2;
    struct addr a = { 40, 0, num(argv[2]), 2, 0, {0} };
    static unsigned char out[30000], in[40000];
    long r;
    int fd = syscall3(SYS_socket, 40, 1, 0);
    if (fd < 0) return fail("socket", fd);
    if (argv[1][0] == 'r') {
        r = syscall3(SYS_connect, fd, &a, 16);
        return r == -104 ? 0 : fail("connect should give ECONNRESET, not", r);
    }
    if (argv[1][0] == 'l') {
        a.cid = -1;
        if ((r = syscall3(SYS_bind, fd, &a, 16)) < 0) return fail("bind", r);
        if ((r = syscall3(SYS_listen, fd, 4, 0)) < 0) return fail("listen", r);
        print("listening\n");
        struct pollfd_ p = { fd, 1, 0 };
        if (syscall3(SYS_poll_, &p, 1, 20000) != 1) return fail("poll", p.revents);
        unsigned len = 16;
        int c = syscall3(SYS_accept, fd, &a, &len);
        if (c < 0) return fail("accept", c);
        if (a.cid != 2 || len != 16) return fail("accepted from", a.cid);
        long total = 0;
        while ((r = read(c, in, sizeof in)) > 0) {
            if (write(c, in, r) != r) return fail("write", total);
            total += r;
        }
        if (r < 0) return fail("read", r);
        print("echoed "); print_num(total); print("\n");
        return 0;
    }
    if ((r = syscall3(SYS_connect, fd, &a, 16)) < 0) return fail("connect", r);
    unsigned len = 16;
    if (syscall3(SYS_getpeername, fd, &a, &len) < 0 || a.cid != 2) return fail("getpeername", a.cid);
    long total = num(argv[3]);
    /* One process writes while the other reads: more than the buffers hold. */
    long pid = fork();
    if (pid == 0) {
        for (long s = 0; s < total;) {
            long n = total - s < (long)sizeof out ? total - s : (long)sizeof out;
            for (long i = 0; i < n; i++) out[i] = pat(s + i);
            if ((r = write(fd, out, n)) != n) return fail("write", r);
            s += n;
        }
        return syscall3(SYS_shutdown, fd, 1, 0) == 0 ? 0 : 1;
    }
    long got = 0;
    while ((r = read(fd, in, sizeof in)) > 0) {
        for (long i = 0; i < r; i++) if (in[i] != pat(got + i) - 32) return fail("wrong byte at", got + i);
        got += r;
    }
    if (r < 0) return fail("read", r);
    int st = 0;
    wait4(pid, &st, 0, 0);
    if (got != total || st != 0) return fail("came back", got);
    print("ok "); print_num(got); print("\n");
    return 0;
}
