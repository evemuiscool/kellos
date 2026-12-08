/* TCP server side over loopback: listen/accept, a forked client sends a
 * length-prefixed 200 KB payload (exercises windowing), the server replies with a
 * checksum, twice (two connections on one listener); a connect to a port nobody
 * listens on is refused. */
#include "sys.h"
#include "net.h"

#define PORT 7777
#define LEN (200 * 1024)
static const unsigned char LO[4] = { 127, 0, 0, 1 };

static int read_full(int fd, void *buf, long n) {
    char *p = buf;
    while (n > 0) {
        long r = read(fd, p, n);
        if (r <= 0) return -1;
        p += r; n -= r;
    }
    return 0;
}

static unsigned long sum_of(long n) {
    unsigned long s = 0;
    for (long i = 0; i < n; i++) s = s * 31 + (unsigned char)(i * 7);
    return s;
}

static int client(void) {
    struct sockaddr_in a = make_addr(LO, PORT);
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0 || connect(fd, &a) < 0) { print("client: connect failed\n"); return 1; }
    long len = LEN;
    write(fd, &len, sizeof len);
    static char buf[LEN];
    for (long i = 0; i < LEN; i++) buf[i] = (char)(i * 7);
    for (long off = 0; off < LEN; ) {
        long w = write(fd, buf + off, LEN - off);
        if (w <= 0) { print("client: write failed\n"); return 1; }
        off += w;
    }
    unsigned long got;
    if (read_full(fd, &got, sizeof got) < 0) { print("client: no reply\n"); return 1; }
    char c;
    if (read(fd, &c, 1) != 0) { print("client: expected EOF\n"); return 1; }
    close(fd);
    return got == sum_of(LEN) ? 0 : 1;
}

int main(void) {
    int ls = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in a = make_addr(LO, PORT);
    if (ls < 0 || bind(ls, &a) < 0) { print("bind failed\n"); return 1; }
    if (listen(ls, 4) < 0) { print("listen failed\n"); return 1; }

    for (int round = 0; round < 2; round++) {
        long pid = fork();
        if (pid == 0) { close(ls); exit(client()); }
        struct sockaddr_in peer;
        int c = accept(ls, &peer);
        if (c < 0) { print("accept failed\n"); return 1; }
        if (peer.addr[0] != 10 && peer.addr[0] != 127) { print("odd peer address\n"); return 1; }
        long len;
        static char buf[LEN];
        if (read_full(c, &len, sizeof len) < 0 || len != LEN || read_full(c, buf, len) < 0) {
            print("server: short read\n"); return 1;
        }
        unsigned long s = 0;
        for (long i = 0; i < len; i++) s = s * 31 + (unsigned char)buf[i];
        write(c, &s, sizeof s);
        close(c);
        int st;
        wait4(pid, &st, 0, 0);
        if (WEXITSTATUS(st) != 0) { print("client failed in round "); print_num(round); print("\n"); return 1; }
        print("round "); print_num(round); print(" ok\n");
    }
    close(ls);

    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in none = make_addr(LO, PORT + 1);
    long r = connect(fd, &none);
    close(fd);
    if (r != -111) { print("expected ECONNREFUSED, got "); print_num(r); print("\n"); return 1; }
    print("tcp server ok\n");
    return 0;
}
