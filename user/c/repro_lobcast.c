/* Syzkaller regression: SIOCSIFBRDADDR could make 127.0.0.1 lo's broadcast address, and
 * then TCP to 127.0.0.1 was dropped as broadcast (it cut syzkaller's own connection).
 * Linux: a local address stays one. Passes if a TCP connection still gets through. */
#include "net.h"

#define SYS_poll 7
#define SIOCGIFBRDADDR 0x8919
#define SIOCSIFBRDADDR 0x891a
#define SOCK_NONBLOCK 04000
#define EINPROGRESS 115

struct ifreq { char name[16]; struct sockaddr_in addr; char pad[8]; };
struct pollfd { int fd; short events, revents; };

int main(void) {
    static const unsigned char lo[4] = { 127, 0, 0, 1 };
    const char *fail = 0;
    struct sockaddr_in a = make_addr(lo, 7321);
    int l = socket(AF_INET, SOCK_STREAM, 0), c = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    struct ifreq old = { "lo", { 0 }, { 0 } }, new = { "lo", make_addr(lo, 0), { 0 } };

    if (bind(l, &a) || listen(l, 1)) fail = "listen";
    if (syscall3(SYS_ioctl, l, SIOCGIFBRDADDR, &old)) fail = "SIOCGIFBRDADDR";
    if (syscall3(SYS_ioctl, l, SIOCSIFBRDADDR, &new)) fail = "SIOCSIFBRDADDR";
    if (!fail) {
        struct pollfd p = { l, 1 /* POLLIN */, 0 };
        int r = connect(c, &a);
        if (r && r != -EINPROGRESS) fail = "connect";
        else if (syscall3(SYS_poll, &p, 1, 3000) != 1) fail = "no connection within 3 s";
    }
    old.addr.family = AF_INET;
    syscall3(SYS_ioctl, l, SIOCSIFBRDADDR, &old);

    if (fail) { print("repro_lobcast: FAIL "); print(fail); print("\n"); return 1; }
    print("repro_lobcast: ok\n");
    return 0;
}
