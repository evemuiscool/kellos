/* Simulated WiFi radios, set up exactly the way syzkaller's executor sets up its WiFi
 * emulation (initialize_wifi_devices in executor/common_linux.h): /dev/rfkill
 * unblocks everything, generic netlink gives the ids of MAC80211_HWSIM and nl80211, two
 * radios with addresses 08:02:11:00:00:0N become wlan0 and wlan1, each becomes an
 * ad-hoc member (SET_INTERFACE), comes up (SIOCSIFFLAGS) and joins the same network
 * (JOIN_IBSS), and RTM_GETLINK says IF_OPER_UP. Then frames get from one to the other,
 * a frame injected with HWSIM_CMD_FRAME is taken, the kill switch takes interfaces down,
 * and HWSIM_CMD_DEL_RADIO removes one. Before that, two processes (executors) do it in
 * network namespaces of their own: the first renames its wlan0 and has another radio take
 * the name, which must leave nothing behind for the second (syzkaller, "failed set up IBSS
 * network"). Passes if all of that works. */
#include "sys.h"

#define SYS_socket 41
#define SYS_sendto 44
#define SYS_recvfrom 45
#define SYS_bind 49
#define SYS_unshare 272
#define CLONE_NEWNET 0x40000000
#define EEXIST 17
#define ENOSPC 28
#define SIOCSIFNAME 0x8923
#define O_NONBLOCK 04000
#define MSG_DONTWAIT 0x40
#define EAGAIN 11
#define EPERM 1
#define ENODEV 19
#define EINVAL 22
#define EOPNOTSUPP 95
#define EALREADY 114
#define ENETDOWN 100
#define ERFKILL 132

#define SIOCGIFFLAGS 0x8913
#define SIOCSIFFLAGS 0x8914
#define SIOCGIFINDEX 0x8933
#define IFF_UP 1

#define GENL_ID_CTRL 0x10
#define CTRL_CMD_GETFAMILY 3
#define CTRL_ATTR_FAMILY_ID 1
#define CTRL_ATTR_FAMILY_NAME 2
#define HWSIM_CMD_REGISTER 1
#define HWSIM_CMD_FRAME 2
#define HWSIM_CMD_NEW_RADIO 4
#define HWSIM_CMD_DEL_RADIO 5
#define HWSIM_CMD_GET_RADIO 6
#define HWSIM_ATTR_ADDR_RECEIVER 1
#define HWSIM_ATTR_FRAME 3
#define HWSIM_ATTR_RX_RATE 5
#define HWSIM_ATTR_SIGNAL 6
#define HWSIM_ATTR_RADIO_ID 10
#define HWSIM_ATTR_SUPPORT_P2P_DEVICE 14
#define HWSIM_ATTR_PERM_ADDR 22
#define NL80211_CMD_GET_INTERFACE 5
#define NL80211_CMD_SET_INTERFACE 6
#define NL80211_CMD_NEW_INTERFACE 7
#define NL80211_CMD_JOIN_IBSS 43
#define NL80211_ATTR_IFINDEX 3
#define NL80211_ATTR_IFTYPE 5
#define NL80211_ATTR_MAC 6
#define NL80211_ATTR_WIPHY_FREQ 38
#define NL80211_ATTR_SSID 52
#define NL80211_ATTR_FREQ_FIXED 60
#define NL80211_IFTYPE_ADHOC 1
#define RTM_NEWLINK 16
#define RTM_GETLINK 18
#define IFLA_OPERSTATE 16
#define IF_OPER_UP 6

struct ifreq { char name[16]; unsigned char u[24]; };

static int fails;
static void check(const char *what, long r, long want) {
    if (r == want) return;
    print("wifisim: FAIL "); print(what); print(": "); print_num(r); print(", want "); print_num(want); print("\n"); fails++;
}
static long ioctl(int fd, unsigned long cmd, void *arg) { return syscall3(SYS_ioctl, fd, cmd, arg); }
static void cpy(void *d, const void *s, long n) { for (long i = 0; i < n; i++) ((unsigned char *)d)[i] = ((const unsigned char *)s)[i]; }
static int same(const void *a, const void *b, long n) { for (long i = 0; i < n; i++) if (((const unsigned char *)a)[i] != ((const unsigned char *)b)[i]) return 0; return 1; }
static void zero(void *d, long n) { for (long i = 0; i < n; i++) ((unsigned char *)d)[i] = 0; }
static void sleep_ms(long ms) { struct timespec t = { 0, ms * 1000000 }; nanosleep(&t); }

/* ---------------- netlink, as the executor does it ---------------- */

struct nlmsg { unsigned char buf[4096]; long pos; };

static void nl_init(struct nlmsg *m, int type, const void *hdr, int hlen) {
    zero(m->buf, 64);
    *(unsigned short *)(m->buf + 4) = type;
    *(unsigned short *)(m->buf + 6) = 1 | 4;      /* NLM_F_REQUEST | NLM_F_ACK */
    cpy(m->buf + 16, hdr, hlen);
    m->pos = 16 + ((hlen + 3) & ~3);
}
static void nl_attr(struct nlmsg *m, int type, const void *data, int len) {
    unsigned char *a = m->buf + m->pos;
    *(unsigned short *)a = 4 + len;
    *(unsigned short *)(a + 2) = type;
    cpy(a + 4, data, len);
    m->pos += (4 + len + 3) & ~3;
}
static void genl(struct nlmsg *m, int family, int cmd) {
    unsigned char g[4] = { cmd, 1, 0, 0 };
    nl_init(m, family, g, 4);
}

/* Send, then read one datagram: the reply of type `reply_type` (its length in *n), or
 * NLMSG_ERROR's error. netlink_send_ext. */
static long nl_send(struct nlmsg *m, int s, int reply_type, long *n) {
    *(unsigned int *)m->buf = m->pos;
    unsigned char addr[12] = { 16, 0 };            /* AF_NETLINK, to the kernel */
    long r = syscall6(SYS_sendto, s, (long)m->buf, m->pos, 0, (long)addr, sizeof addr);
    if (r != m->pos) return -1000;
    r = syscall6(SYS_recvfrom, s, (long)m->buf, sizeof m->buf, 0, 0, 0);
    if (n) *n = 0;
    if (r < 16) return -1001;
    int type = *(unsigned short *)(m->buf + 4);
    if (type == 3) return 0;                       /* NLMSG_DONE */
    if (n && type == reply_type) { *n = r; return 0; }
    if (type != 2) return -1002;
    return *(int *)(m->buf + 16);
}

static int family_id(int s, const char *name) {
    struct nlmsg m;
    long n;
    genl(&m, GENL_ID_CTRL, CTRL_CMD_GETFAMILY);
    nl_attr(&m, CTRL_ATTR_FAMILY_NAME, name, strlen(name) + 1);
    if (nl_send(&m, s, GENL_ID_CTRL, &n) < 0) return -1;
    int id = 0;
    for (long off = 20; off + 4 <= n; ) {
        unsigned short len = *(unsigned short *)(m.buf + off), type = *(unsigned short *)(m.buf + off + 2);
        if (len < 4) break;
        if (type == CTRL_ATTR_FAMILY_ID) { id = *(unsigned short *)(m.buf + off + 4); break; }
        off += (len + 3) & ~3;
    }
    /* The acknowledgement comes in a datagram of its own. */
    unsigned char ack[256];
    long r = syscall6(SYS_recvfrom, s, (long)ack, sizeof ack, MSG_DONTWAIT, 0, 0);
    check("GETFAMILY acknowledgement", r >= 20 && ack[4] == 2 && *(int *)(ack + 16) == 0, 1);
    return id ? id : -1;
}

static int if_index(const char *name) {
    struct ifreq ifr;
    zero(&ifr, sizeof ifr);
    strcpy(ifr.name, name);
    int s = syscall3(SYS_socket, 2, 2, 0);
    long r = ioctl(s, SIOCGIFINDEX, &ifr);
    close(s);
    return r < 0 ? 0 : *(int *)ifr.u;
}

static long set_up(const char *name, int on) {
    struct ifreq ifr;
    zero(&ifr, sizeof ifr);
    strcpy(ifr.name, name);
    int s = syscall3(SYS_socket, 2, 2, 0);
    long r = ioctl(s, SIOCGIFFLAGS, &ifr);
    if (r == 0) {
        if (on) ifr.u[0] |= IFF_UP; else ifr.u[0] &= ~IFF_UP;
        r = ioctl(s, SIOCSIFFLAGS, &ifr);
    }
    close(s);
    return r;
}

static int operstate(int ifindex) {
    struct nlmsg m;
    unsigned char info[16];
    zero(info, sizeof info);
    *(int *)(info + 4) = ifindex;
    nl_init(&m, RTM_GETLINK, info, sizeof info);
    int s = syscall3(SYS_socket, 16, 3, 0);
    long n;
    long r = nl_send(&m, s, RTM_NEWLINK, &n);
    close(s);
    if (r < 0) return -1;
    for (long off = 32; off + 4 <= n; ) {
        unsigned short len = *(unsigned short *)(m.buf + off), type = *(unsigned short *)(m.buf + off + 2);
        if (len < 4) break;
        if (type == IFLA_OPERSTATE) return m.buf[off + 4];
        off += (len + 3) & ~3;
    }
    return -1;
}

static const unsigned char SSID[6] = { 0x10, 0x10, 0x10, 0x10, 0x10, 0x10 };
static const unsigned char BSSID[6] = { 0x50, 0x50, 0x50, 0x50, 0x50, 0x50 };
static int hwsim, nl80211;

static long new_radio(int s, int n) {
    struct nlmsg m;
    unsigned char mac[6] = { 0x08, 0x02, 0x11, 0x00, 0x00, n };
    genl(&m, hwsim, HWSIM_CMD_NEW_RADIO);
    nl_attr(&m, HWSIM_ATTR_SUPPORT_P2P_DEVICE, 0, 0);
    nl_attr(&m, HWSIM_ATTR_PERM_ADDR, mac, 6);
    return nl_send(&m, s, 0, 0);
}

static long set_iftype(int s, int ifindex, int type) {
    struct nlmsg m;
    genl(&m, nl80211, NL80211_CMD_SET_INTERFACE);
    nl_attr(&m, NL80211_ATTR_IFINDEX, &ifindex, 4);
    nl_attr(&m, NL80211_ATTR_IFTYPE, &type, 4);
    return nl_send(&m, s, 0, 0);
}

static long join_ibss(int s, int ifindex) {
    struct nlmsg m;
    int freq = 2412;
    genl(&m, nl80211, NL80211_CMD_JOIN_IBSS);
    nl_attr(&m, NL80211_ATTR_IFINDEX, &ifindex, 4);
    nl_attr(&m, NL80211_ATTR_SSID, SSID, 6);
    nl_attr(&m, NL80211_ATTR_WIPHY_FREQ, &freq, 4);
    nl_attr(&m, NL80211_ATTR_MAC, BSSID, 6);
    nl_attr(&m, NL80211_ATTR_FREQ_FIXED, 0, 0);
    return nl_send(&m, s, 0, 0);
}

/* initialize_wifi_devices, checking each step. */
static void setup(const char *round) {
    print("wifisim: setup "); print(round); print("\n");
    int rf = open("/dev/rfkill", O_RDWR, 0);
    check("open /dev/rfkill", rf >= 0, 1);
    unsigned char ev[8] = { 0, 0, 0, 0, 0 /* RFKILL_TYPE_ALL */, 3 /* RFKILL_OP_CHANGE_ALL */, 0, 0 };
    check("write /dev/rfkill", write(rf, ev, sizeof ev), 8);
    close(rf);
    int s = syscall3(SYS_socket, 16, 3, 16);       /* NETLINK_GENERIC */
    check("socket", s >= 0, 1);
    hwsim = family_id(s, "MAC80211_HWSIM");
    nl80211 = family_id(s, "nl80211");
    check("MAC80211_HWSIM family", hwsim > 0, 1);
    check("nl80211 family", nl80211 > 0, 1);
    for (int n = 0; n < 2; n++) {
        char name[6] = "wlan0";
        name[4] += n;
        check("HWSIM_CMD_NEW_RADIO", new_radio(s, n), 0);
        int i = if_index(name);
        check("radio's interface", i > 0, 1);
        check("SET_INTERFACE ad-hoc", set_iftype(s, i, NL80211_IFTYPE_ADHOC), 0);
        check("up", set_up(name, 1), 0);
        check("JOIN_IBSS", join_ibss(s, i), 0);
    }
    for (int n = 0; n < 2; n++) {
        char name[6] = "wlan0";
        name[4] += n;
        int i = if_index(name), st = -1;
        for (int t = 0; t < 2000 && st != IF_OPER_UP; t++) { sleep_ms(1); st = operstate(i); }
        check("IF_OPER_UP", st, IF_OPER_UP);
    }
    close(s);
}

/* A frame sent on wlan0 arrives on wlan1. */
static void frames_flow(void) {
    int i0 = if_index("wlan0"), i1 = if_index("wlan1");
    int tx = syscall3(SYS_socket, 17, 3, 0);       /* AF_PACKET, SOCK_RAW, not receiving */
    int rx = syscall3(SYS_socket, 17, 3, 0xb588);  /* ETH_P 0x88b5 */
    unsigned char ll[20];
    zero(ll, sizeof ll);
    ll[0] = 17; ll[2] = 0x88; ll[3] = 0xb5; *(int *)(ll + 4) = i1;
    check("bind wlan1", syscall3(SYS_bind, rx, ll, sizeof ll), 0);
    unsigned char f[64], got[2048];
    zero(f, sizeof f);
    for (int k = 0; k < 6; k++) f[k] = 0xff;
    f[6] = 0x08; f[7] = 0x02; f[8] = 0x11;
    f[12] = 0x88; f[13] = 0xb5;
    cpy(f + 14, "over the air", 12);
    zero(ll, sizeof ll);
    ll[0] = 17; ll[2] = 0x88; ll[3] = 0xb5; *(int *)(ll + 4) = i0; ll[11] = 6;
    for (int k = 0; k < 6; k++) ll[12 + k] = 0xff;
    check("send on wlan0", syscall6(SYS_sendto, tx, (long)f, 60, 0, (long)ll, sizeof ll), 60);
    int ok = 0;
    for (int t = 0; t < 200 && !ok; t++) {
        long n = syscall6(SYS_recvfrom, rx, (long)got, sizeof got, MSG_DONTWAIT, 0, 0);
        if (n >= 26 && same(got + 14, "over the air", 12)) ok = 1; else if (n == -EAGAIN) sleep_ms(10);
    }
    check("frame heard on wlan1", ok, 1);
    close(tx);
    close(rx);
}

/* syz_80211_inject_frame: register as the medium, hand wlan0 a beacon, close. */
static void inject(void) {
    int s = syscall3(SYS_socket, 16, 3, 16);
    struct nlmsg m;
    genl(&m, hwsim, HWSIM_CMD_FRAME);
    unsigned char to[6] = { 0x08, 0x02, 0x11, 0, 0, 0 };
    unsigned char b[64];
    zero(b, sizeof b);
    b[0] = 0x80;                                   /* beacon */
    for (int k = 0; k < 6; k++) b[4 + k] = 0xff;
    cpy(b + 10, "\x02\x22\x22\x22\x22\x22", 6); cpy(b + 16, "\x02\x22\x22\x22\x22\x22", 6);
    b[32] = 100; b[34] = 0x02;                     /* interval, IBSS */
    b[36] = 0; b[37] = 4; cpy(b + 38, "fuzz", 4);
    int rate = 1, signal = 0;
    nl_attr(&m, HWSIM_ATTR_RX_RATE, &rate, 4);
    nl_attr(&m, HWSIM_ATTR_SIGNAL, &signal, 4);
    nl_attr(&m, HWSIM_ATTR_ADDR_RECEIVER, to, 6);
    nl_attr(&m, HWSIM_ATTR_FRAME, b, 42);
    check("FRAME before REGISTER", nl_send(&m, s, 0, 0), -EINVAL);
    genl(&m, hwsim, HWSIM_CMD_REGISTER);
    check("REGISTER", nl_send(&m, s, 0, 0), 0);
    int s2 = syscall3(SYS_socket, 16, 3, 16);
    genl(&m, hwsim, HWSIM_CMD_REGISTER);
    check("second REGISTER", nl_send(&m, s2, 0, 0), -16);
    genl(&m, hwsim, HWSIM_CMD_FRAME);
    nl_attr(&m, HWSIM_ATTR_RX_RATE, &rate, 4);
    nl_attr(&m, HWSIM_ATTR_SIGNAL, &signal, 4);
    nl_attr(&m, HWSIM_ATTR_ADDR_RECEIVER, to, 6);
    nl_attr(&m, HWSIM_ATTR_FRAME, b, 42);
    check("FRAME", nl_send(&m, s, 0, 0), 0);
    genl(&m, hwsim, HWSIM_CMD_FRAME);
    nl_attr(&m, HWSIM_ATTR_RX_RATE, &rate, 4);
    nl_attr(&m, HWSIM_ATTR_SIGNAL, &signal, 4);
    nl_attr(&m, HWSIM_ATTR_ADDR_RECEIVER, to, 6);
    nl_attr(&m, HWSIM_ATTR_FRAME, b, 10);
    check("FRAME too short", nl_send(&m, s, 0, 0), -EINVAL);
    close(s);
    /* Closing it unregistered it. */
    genl(&m, hwsim, HWSIM_CMD_REGISTER);
    check("REGISTER after close", nl_send(&m, s2, 0, 0), 0);
    close(s2);
}

/* GET_INTERFACE dump: both radios, ad-hoc, on the network. */
static void interfaces(void) {
    int s = syscall3(SYS_socket, 16, 3, 16);
    struct nlmsg m;
    genl(&m, nl80211, NL80211_CMD_GET_INTERFACE);
    *(unsigned short *)(m.buf + 6) |= 0x300;      /* NLM_F_DUMP */
    *(unsigned int *)m.buf = m.pos;
    unsigned char addr[12] = { 16, 0 };
    syscall6(SYS_sendto, s, (long)m.buf, m.pos, 0, (long)addr, sizeof addr);
    long n = syscall6(SYS_recvfrom, s, (long)m.buf, sizeof m.buf, 0, 0, 0);
    int adhoc = 0, ssid = 0, msgs = 0;
    for (long off = 0; off + 16 <= n; ) {
        unsigned int len = *(unsigned int *)(m.buf + off);
        if (len < 16) break;
        if (*(unsigned short *)(m.buf + off + 4) == nl80211 && m.buf[off + 16] == NL80211_CMD_NEW_INTERFACE) {
            msgs++;
            for (long a = off + 20; a + 4 <= off + len; ) {
                unsigned short al = *(unsigned short *)(m.buf + a), t = *(unsigned short *)(m.buf + a + 2);
                if (al < 4) break;
                if (t == NL80211_ATTR_IFTYPE && *(int *)(m.buf + a + 4) == NL80211_IFTYPE_ADHOC) adhoc++;
                if (t == NL80211_ATTR_SSID && al == 10 && same(m.buf + a + 4, SSID, 6)) ssid++;
                a += (al + 3) & ~3;
            }
        }
        off += (len + 3) & ~3;
    }
    check("interfaces", msgs, 2);
    check("ad-hoc interfaces", adhoc, 2);
    check("interfaces on the network", ssid, 2);
    close(s);
}

static void errors(void) {
    int s = syscall3(SYS_socket, 16, 3, 16);
    int i0 = if_index("wlan0");
    check("NEW_RADIO with a taken address", new_radio(s, 0), -EEXIST);
    check("JOIN_IBSS again", join_ibss(s, i0), -EALREADY);
    check("SET_INTERFACE monitor", set_iftype(s, i0, 6), -EOPNOTSUPP);
    check("SET_INTERFACE no such interface", set_iftype(s, 9999, 1), -ENODEV);
    struct nlmsg m;
    genl(&m, nl80211, NL80211_CMD_JOIN_IBSS);
    check("JOIN_IBSS naming nothing", nl_send(&m, s, 0, 0), -EINVAL);
    genl(&m, 0x7ff0, 1);
    check("unknown family", nl_send(&m, s, 0, 0), -2);
    close(s);
}

/* The kill switch: blocking takes the interfaces down and keeps them down. */
static void rfkill(void) {
    int rf = open("/dev/rfkill", O_RDWR | O_NONBLOCK, 0);
    unsigned char ev[16];
    int adds = 0;
    long n;
    while ((n = read(rf, ev, sizeof ev)) == 8) if (ev[4] == 1 && ev[5] == 0) adds++;
    check("rfkill ADD events", adds, 2);
    check("then nothing", n, -EAGAIN);
    unsigned char block[8] = { 0, 0, 0, 0, 1 /* WLAN */, 3, 1, 0 };
    check("block WLAN", write(rf, block, 8), 8);
    check("wlan0 down", operstate(if_index("wlan0")) == IF_OPER_UP, 0);
    check("up while blocked", set_up("wlan0", 1), -ERFKILL);
    int changes = 0;
    while ((n = read(rf, ev, sizeof ev)) == 8) if (ev[5] == 2 && ev[6] == 1) changes++;
    check("rfkill CHANGE events", changes, 2);
    unsigned char bad[8] = { 0, 0, 0, 0, 1, 7, 0, 0 };
    check("bad op", write(rf, bad, 8), -EINVAL);
    check("short write", write(rf, block, 6), -EINVAL);
    block[6] = 0;
    check("unblock", write(rf, block, 8), 8);
    check("up again", set_up("wlan0", 1), 0);
    close(rf);
}

static void del_radio(void) {
    int s = syscall3(SYS_socket, 16, 3, 16);
    struct nlmsg m;
    long n;
    /* There are two radios; wlan1's was made second: the higher id. */
    int found = -1, count = 0;
    for (int id = 0; id < 16; id++) {
        genl(&m, hwsim, HWSIM_CMD_GET_RADIO);
        nl_attr(&m, HWSIM_ATTR_RADIO_ID, &id, 4);
        if (nl_send(&m, s, hwsim, &n) == 0 && n > 0) {
            unsigned char ack[64];
            check("GET_RADIO acknowledgement", syscall6(SYS_recvfrom, s, (long)ack, sizeof ack, MSG_DONTWAIT, 0, 0) >= 20, 1);
            found = id;
            count++;
        }
    }
    check("radios", count, 2);
    check("radios found", found > 0, 1);
    genl(&m, hwsim, HWSIM_CMD_DEL_RADIO);
    nl_attr(&m, HWSIM_ATTR_RADIO_ID, &found, 4);
    check("DEL_RADIO", nl_send(&m, s, 0, 0), 0);
    check("wlan1 gone", if_index("wlan1"), 0);
    genl(&m, hwsim, HWSIM_CMD_DEL_RADIO);
    nl_attr(&m, HWSIM_ATTR_RADIO_ID, &found, 4);
    check("DEL_RADIO again", nl_send(&m, s, 0, 0), -ENODEV);
    /* An executor starting again makes it anew. */
    check("NEW_RADIO for wlan1 again", new_radio(s, 1), 0);
    check("wlan1 back", if_index("wlan1") > 0, 1);
    close(s);
}

/* An executor process in a network namespace of its own, making a mess if `mess`. */
static void in_namespace(const char *round, int mess) {
    int st = -1;
    long pid = fork();
    if (pid == 0) {
        check("unshare", syscall3(SYS_unshare, CLONE_NEWNET, 0, 0), 0);
        check("no radio in a new namespace", if_index("wlan0"), 0);
        setup(round);
        frames_flow();
        inject();
        interfaces();
        if (mess) {
            struct ifreq ifr;
            zero(&ifr, sizeof ifr);
            strcpy(ifr.name, "wlan0");
            strcpy((char *)ifr.u, "other");
            check("down", set_up("wlan0", 0), 0);
            int s = syscall3(SYS_socket, 2, 2, 0);
            check("rename wlan0", ioctl(s, SIOCSIFNAME, &ifr), 0);
            close(s);
            s = syscall3(SYS_socket, 16, 3, 16);
            check("a third radio", new_radio(s, 2), 0);
            int i = if_index("wlan0");
            check("is wlan0", i > 0, 1);
            check("ad-hoc", set_iftype(s, i, NL80211_IFTYPE_ADHOC), 0);
            check("up", set_up("wlan0", 1), 0);
            check("on the network", join_ibss(s, i), 0);
            close(s);
        }
        exit(fails != 0);
    }
    check("wait", wait4(pid, &st, 0, 0), pid);
    check("executor in a namespace", st, 0);
}

/* A namespace with all the radios it may have doesn't keep another from having some.
 * (Programs that made radios in the initial namespace, where they stay, used to leave
 * syzkaller's next executor none.) */
static void full_namespace(void) {
    int st = -1;
    long pid = fork();
    if (pid == 0) {
        check("unshare", syscall3(SYS_unshare, CLONE_NEWNET, 0, 0), 0);
        int s = syscall3(SYS_socket, 16, 3, 16);
        int n = 0;
        long r;
        while ((r = new_radio(s, n)) == 0 && n < 100) n++;
        check("radios in a full namespace", n, 32);
        check("one more", r, -ENOSPC);
        in_namespace("beside a full one", 0);
        close(s);
        exit(fails != 0);
    }
    check("wait", wait4(pid, &st, 0, 0), pid);
    check("full namespace", st, 0);
}

int main(void) {
    in_namespace("in a namespace", 1);
    in_namespace("in the next one", 0);
    check("nothing of it here", if_index("wlan0"), 0);
    setup("here");
    in_namespace("beside ours", 0);
    check("still two radios", if_index("wlan2"), 0);
    frames_flow();
    inject();
    interfaces();
    errors();
    rfkill();
    del_radio();
    full_namespace();
    if (fails) { print("wifisim: FAILED\n"); return 1; }
    print("wifisim: ok\n");
    return 0;
}
