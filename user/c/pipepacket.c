/* Packet-mode pipes (pipe2 with O_DIRECT): a read takes one packet, and drops the rest of
 * one that doesn't fit; long writes are split into PIPE_BUF packets. Also passes on Linux. */
#include "sys.h"

#define SYS_pipe2_ 293
#define SYS_fcntl_ 72
#define F_GETFL 3
#define F_SETFL 4
#define NONBLOCK 04000
#define DIRECT 040000

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("pipepacket: FAIL "); print(what); print("\n"); fails++; }
}

int main(void) {
    static char buf[16384];
    int p[2];
    check("pipe2(O_DIRECT)", syscall3(SYS_pipe2_, p, DIRECT | NONBLOCK, 0) == 0);
    write(p[1], "abc", 3);
    write(p[1], "defgh", 5);
    write(p[1], "ij", 2);
    check("one packet per read", read(p[0], buf, 100) == 3 && buf[0] == 'a');
    check("a short read", read(p[0], buf, 2) == 2 && buf[0] == 'd');
    check("drops the packet's rest", read(p[0], buf, 100) == 2 && buf[0] == 'i');
    check("then empty", read(p[0], buf, 100) == -11);
    check("long write", write(p[1], buf, 10000) == 10000);
    check("split 1", read(p[0], buf, 16384) == 4096);
    check("split 2", read(p[0], buf, 16384) == 4096);
    check("split 3", read(p[0], buf, 16384) == 10000 - 8192);
    /* Turned off and on with F_SETFL. (Packets written behind unread plain bytes are not
     * tested: Linux joins them to the bytes if they share a page, Kellos never does.) */
    check("F_GETFL", syscall3(SYS_fcntl_, p[1], F_GETFL, 0) & DIRECT);
    check("F_SETFL off", syscall3(SYS_fcntl_, p[1], F_SETFL, NONBLOCK) == 0);
    write(p[1], "ab", 2);
    write(p[1], "cd", 2);
    check("plain bytes join up", read(p[0], buf, 100) == 4);
    check("F_SETFL on", syscall3(SYS_fcntl_, p[1], F_SETFL, NONBLOCK | DIRECT) == 0);
    write(p[1], "ef", 2);
    write(p[1], "gh", 2);
    check("packets again", read(p[0], buf, 100) == 2 && buf[0] == 'e' && read(p[0], buf, 100) == 2);
    /* Fill it with packets, empty it, and see that nothing is left over. */
    long in = 0, out = 0, n;
    while ((n = write(p[1], buf, 4096)) > 0) in += n;
    check("full: EAGAIN", n == -11);
    while ((n = read(p[0], buf, 16384)) > 0) out += n;
    check("all of it read", in == out && in == 65536);

    if (fails) return 1;
    print("pipepacket: ok\n");
    return 0;
}
