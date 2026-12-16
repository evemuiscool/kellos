/* TAP devices (/dev/net/tun), set up the way syzkaller sets up its syz_tun: TUNSETIFF,
 * the MAC and IFF_UP by RTM_NEWLINK, an IPv4 address. Then frames written to the file
 * get answers read from it (ARP, ping), and closing the file removes the interface.
 * Passes if all of that works and the bad calls fail like on Linux. */
#include "sys.h"

#define SYS_socket 41
#define SYS_sendto 44
#define SYS_recvfrom 45
#define O_NONBLOCK 04000
#define EAGAIN 11
#define ENODEV 19
#define EINVAL 22
#define EBUSY 16
#define EBADFD 77

#define TUNSETIFF 0x400454ca
#define TUNGETIFF 0x800454d2
#define TUNGETFEATURES 0x800454cf
#define IFF_TUN 0x0001
#define IFF_TAP 0x0002
#define IFF_NO_PI 0x1000
#define SIOCSIFADDR 0x8916
#define SIOCSIFNETMASK 0x891c
#define SIOCGIFHWADDR 0x8927
#define SIOCGIFINDEX 0x8933

static const unsigned char LOCAL_MAC[6] = { 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa };
static const unsigned char REMOTE_MAC[6] = { 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xbb };
static const unsigned char LOCAL_IP[4] = { 172, 20, 20, 170 };
static const unsigned char REMOTE_IP[4] = { 172, 20, 20, 187 };

struct ifreq { char name[16]; unsigned char u[24]; };

static int fails;
static void check(const char *what, long r, long want) {
    if (r == want) return;
    print("tuntest: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++;
}
static long ioctl(int fd, unsigned long cmd, void *arg) { return syscall3(SYS_ioctl, fd, cmd, arg); }
static void cpy(void *d, const void *s, long n) { for (long i = 0; i < n; i++) ((unsigned char *)d)[i] = ((const unsigned char *)s)[i]; }
static int same(const void *a, const void *b, long n) { for (long i = 0; i < n; i++) if (((const unsigned char *)a)[i] != ((const unsigned char *)b)[i]) return 0; return 1; }
static void zero(void *d, long n) { for (long i = 0; i < n; i++) ((unsigned char *)d)[i] = 0; }
static void sleep_ms(long ms) { struct timespec t = { 0, ms * 1000000 }; nanosleep(&t); }

static unsigned short csum(const unsigned char *p, long n) {
    unsigned long s = 0;
    for (long i = 0; i + 1 < n; i += 2) s += p[i] << 8 | p[i + 1];
    if (n & 1) s += p[n - 1] << 8;
    while (s >> 16) s = (s & 0xffff) + (s >> 16);
    return ~s;
}

/* An Ethernet frame from REMOTE_MAC. */
static long eth(unsigned char *f, const unsigned char *dst, int type) {
    cpy(f, dst, 6); cpy(f + 6, REMOTE_MAC, 6);
    f[12] = type >> 8; f[13] = type;
    return 14;
}

static long arp(unsigned char *f, int op, const unsigned char *dst_mac, const unsigned char *target_mac, const unsigned char *target_ip) {
    static const unsigned char bcast[6] = { 0xff, 0xff, 0xff, 0xff, 0xff, 0xff };
    long n = eth(f, op == 1 ? bcast : dst_mac, 0x0806);
    unsigned char *a = f + n;
    a[0] = 0; a[1] = 1; a[2] = 8; a[3] = 0; a[4] = 6; a[5] = 4; a[6] = 0; a[7] = op;
    cpy(a + 8, REMOTE_MAC, 6); cpy(a + 14, REMOTE_IP, 4);
    cpy(a + 18, target_mac, 6); cpy(a + 24, target_ip, 4);
    return n + 28;
}

static long ping(unsigned char *f) {
    long n = eth(f, LOCAL_MAC, 0x0800);
    unsigned char *ip = f + n, *icmp = ip + 20;
    zero(ip, 20 + 16);
    ip[0] = 0x45; ip[3] = 20 + 16; ip[8] = 64; ip[9] = 1;
    cpy(ip + 12, REMOTE_IP, 4); cpy(ip + 16, LOCAL_IP, 4);
    unsigned short c = csum(ip, 20); ip[10] = c >> 8; ip[11] = c;
    icmp[0] = 8; icmp[4] = 0x12; icmp[5] = 0x34; icmp[7] = 1;
    cpy(icmp + 8, "tuntest!", 8);
    c = csum(icmp, 16); icmp[2] = c >> 8; icmp[3] = c;
    return n + 20 + 16;
}

/* Read frames for up to a second, answering the kernel's ARP requests for REMOTE_IP,
 * until one that `want` accepts. */
static int wait_for(int tun, int (*want)(const unsigned char *, long)) {
    unsigned char f[2048], r[64];
    for (int tries = 0; tries < 100; tries++) {
        long n = read(tun, f, sizeof f);
        if (n == -EAGAIN) { sleep_ms(10); continue; }
        if (n < 14) { check("read", n, 14); return 0; }
        if (want(f, n)) return 1;
        if (n >= 42 && f[12] == 8 && f[13] == 6 && f[21] == 1 && same(f + 38, REMOTE_IP, 4))
            check("answer ARP", write(tun, r, arp(r, 2, f + 6, f + 22, f + 28)), 42);
    }
    return 0;
}
static int is_arp_reply(const unsigned char *f, long n) {
    return n >= 42 && f[12] == 8 && f[13] == 6 && f[21] == 2 && same(f + 22, LOCAL_MAC, 6) && same(f + 28, LOCAL_IP, 4)
        && same(f, REMOTE_MAC, 6) && same(f + 38, REMOTE_IP, 4);
}
static int is_echo_reply(const unsigned char *f, long n) {
    return n >= 14 + 20 + 16 && f[12] == 8 && f[13] == 0 && f[23] == 1 && same(f + 26, LOCAL_IP, 4) && same(f + 30, REMOTE_IP, 4)
        && f[34] == 0 && same(f + 42, "tuntest!", 8);
}

/* RTM_NEWLINK: `name` up, with LOCAL_MAC (syzkaller's netlink_device_change). */
static long newlink(const char *name) {
    unsigned char m[64], ack[256];
    zero(m, sizeof m);
    long len = 16 + 16 + 12 + 12;
    m[0] = len; m[4] = 16; m[6] = 1 | 4;          /* RTM_NEWLINK, NLM_F_REQUEST | NLM_F_ACK */
    m[8] = 1;                                       /* seq */
    m[24] = 1; m[28] = 1;                           /* ifi_flags, ifi_change: IFF_UP */
    m[32] = 12; m[34] = 3; cpy(m + 36, name, strlen(name) + 1);  /* IFLA_IFNAME */
    m[44] = 10; m[46] = 1; cpy(m + 48, LOCAL_MAC, 6);            /* IFLA_ADDRESS */
    int s = syscall3(SYS_socket, 16, 3, 0);         /* AF_NETLINK, SOCK_RAW, NETLINK_ROUTE */
    long r = syscall6(SYS_sendto, s, (long)m, len, 0, 0, 0);
    if (r == len) r = syscall6(SYS_recvfrom, s, (long)ack, sizeof ack, 0, 0, 0);
    if (r >= 20 && ack[4] == 2) r = *(int *)(ack + 16); /* NLMSG_ERROR: its error */
    else if (r >= 0) r = -1000;
    close(s);
    return r;
}

static long ifaddr(int s, unsigned long cmd, const char *name, const unsigned char *ip) {
    struct ifreq ifr;
    zero(&ifr, sizeof ifr);
    strcpy(ifr.name, name);
    ifr.u[0] = 2; cpy(ifr.u + 4, ip, 4);            /* sockaddr_in */
    return ioctl(s, cmd, &ifr);
}

int main(void) {
    static const unsigned char mask[4] = { 255, 255, 255, 0 };
    struct ifreq ifr;
    unsigned char f[128];
    int tun = open("/dev/net/tun", O_RDWR | O_NONBLOCK, 0);
    check("open /dev/net/tun", tun >= 0, 1);
    check("read before TUNSETIFF", read(tun, f, sizeof f), -EBADFD);
    unsigned int feat = 0;
    check("TUNGETFEATURES", ioctl(tun, TUNGETFEATURES, &feat), 0);
    check("features", (feat & (IFF_TAP | IFF_NO_PI)) == (IFF_TAP | IFF_NO_PI), 1);

    zero(&ifr, sizeof ifr); strcpy(ifr.name, "syz_tun");
    *(short *)ifr.u = IFF_TUN | IFF_NO_PI;
    check("IFF_TUN", ioctl(tun, TUNSETIFF, &ifr), -EINVAL);
    *(short *)ifr.u = IFF_TAP | IFF_NO_PI;
    check("TUNSETIFF", ioctl(tun, TUNSETIFF, &ifr), 0);
    check("TUNSETIFF again", ioctl(tun, TUNSETIFF, &ifr), -EINVAL);
    int tun2 = open("/dev/net/tun", O_RDWR, 0);
    check("TUNSETIFF taken name", ioctl(tun2, TUNSETIFF, &ifr), -EBUSY);
    zero(&ifr, sizeof ifr);
    check("TUNGETIFF", ioctl(tun, TUNGETIFF, &ifr), 0);
    check("TUNGETIFF name", streq(ifr.name, "syz_tun"), 1);
    check("TUNGETIFF flags", *(short *)ifr.u, IFF_TAP | IFF_NO_PI);

    check("RTM_NEWLINK (MAC, up)", newlink("syz_tun"), 0);
    int s = syscall3(SYS_socket, 2, 2, 0);
    zero(&ifr, sizeof ifr); strcpy(ifr.name, "syz_tun");
    check("SIOCGIFHWADDR", ioctl(s, SIOCGIFHWADDR, &ifr), 0);
    check("MAC set", same(ifr.u + 2, LOCAL_MAC, 6), 1);
    check("SIOCSIFADDR", ifaddr(s, SIOCSIFADDR, "syz_tun", LOCAL_IP), 0);
    check("SIOCSIFNETMASK", ifaddr(s, SIOCSIFNETMASK, "syz_tun", mask), 0);

    while (read(tun, f, sizeof f) > 0) {} /* what the kernel sent on its own (IPv6) */
    check("short frame", write(tun, f, 10), -EINVAL);
    check("ARP request", write(tun, f, arp(f, 1, 0, (const unsigned char *)"\0\0\0\0\0\0", LOCAL_IP)), 42);
    check("ARP reply", wait_for(tun, is_arp_reply), 1);
    check("echo request", write(tun, f, ping(f)), 14 + 20 + 16);
    check("echo reply", wait_for(tun, is_echo_reply), 1);

    close(tun);
    zero(&ifr, sizeof ifr); strcpy(ifr.name, "syz_tun");
    check("gone after close", ioctl(s, SIOCGIFINDEX, &ifr), -ENODEV);
    /* The name is free again, and an empty one is a tapN. */
    zero(&ifr, sizeof ifr);
    *(short *)ifr.u = IFF_TAP;
    check("TUNSETIFF tap%d", ioctl(tun2, TUNSETIFF, &ifr), 0);
    check("tap%d name", ifr.name[0] == 't' && ifr.name[1] == 'a' && ifr.name[2] == 'p' && ifr.name[3] >= '0' && ifr.name[3] <= '9', 1);
    close(tun2);
    close(s);
    if (fails) return 1;
    print("tuntest: ok\n");
    return 0;
}
