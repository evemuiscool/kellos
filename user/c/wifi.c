/* wifi: find and join WiFi networks (/dev/wifi0). Networks joined are kept in
 * /etc/wifi.conf (readable by root only), the last one first: a line each, name, tab,
 * password. `wifi auto` (at boot) joins the first of them in range. */
#include "sys.h"
#include "wifi.h"

#define CONF "/etc/wifi.conf"
#define MAX 200

static struct wifi_network nets[MAX];
static char conf[16384];
static int dev;

static long ioctl(int fd, unsigned long cmd, void *arg) { return syscall3(SYS_ioctl, fd, cmd, arg); }
static void cpy(void *d, const void *s, long n) { for (long i = 0; i < n; i++) ((char *)d)[i] = ((const char *)s)[i]; }
static int same(const void *a, const void *b, long n) { for (long i = 0; i < n; i++) if (((const char *)a)[i] != ((const char *)b)[i]) return 0; return 1; }

/* Names are whatever their owners like: nothing in them may control the terminal. */
static void print_name(const unsigned char *s, int n) {
    if (!n) { print("(hidden)"); return; }
    char b[33];
    for (int i = 0; i < n; i++) b[i] = s[i] < 32 || s[i] == 127 || (s[i] >= 0x80 && s[i] < 0xA0 && (!i || s[i - 1] == 0xC2)) ? '?' : s[i];
    write(1, b, n);
}
static void pad(long n) { while (n-- > 0) print(" "); }

static long networks(int rescan) {
    struct wifi_list l = { MAX, nets };
    long r = rescan ? ioctl(dev, WIFI_SCAN, 0) : 0;
    if (r < 0 || (r = ioctl(dev, WIFI_NETWORKS, &l)) < 0) { eprint("wifi: scan: "); eprint(strerror(r)); eprint("\n"); return r; }
    long n = l.count < MAX ? (long)l.count : MAX;
    for (long i = 1; i < n; i++) /* strongest first */
        for (long j = i; j > 0 && nets[j].signal > nets[j - 1].signal; j--) { struct wifi_network t = nets[j]; nets[j] = nets[j - 1]; nets[j - 1] = t; }
    return n;
}

static int scan(void) {
    static const char *const sec[] = { "open", "WEP/WPA1 (unsupported)", "WPA2", "WPA3 (unsupported)", "802.1X (unsupported)" };
    long n = networks(1);
    if (n < 0) return 1;
    print("SIGNAL   CHANNEL  NETWORK                           SECURITY\n");
    for (long i = 0; i < n; i++) {
        struct wifi_network *w = &nets[i];
        print_num(w->signal); print(" dBm"); pad(w->signal > -100 ? 2 : 1);
        print_num(w->channel); pad(w->channel < 10 ? 8 : w->channel < 100 ? 7 : 6);
        print_name(w->ssid, w->ssid_len); pad(34 - (w->ssid_len ? w->ssid_len : 8));
        print(sec[w->security]); print("\n");
    }
    if (!n) print("no networks in range\n");
    return 0;
}

static int status(void) {
    static const char *const st[] = { "not connected", "searching for", "authenticating with", "associating with", "exchanging keys with", "connected to" };
    struct wifi_status s;
    long r = ioctl(dev, WIFI_STATUS, &s);
    if (r < 0) { eprint("wifi: "); eprint(strerror(r)); eprint("\n"); return 1; }
    print(s.ifname); print(" ("); print(s.driver); print("): "); print(st[s.state]);
    if (s.ssid_len) { print(" "); print_name(s.ssid, s.ssid_len); }
    if (s.state >= WIFI_AUTHENTICATING) { print(", channel "); print_num(s.channel); print(", "); print_num(s.signal); print(" dBm"); }
    if (s.error[0]) { print(" ("); print(s.error); print(")"); }
    print("\n");
    return s.state != WIFI_CONNECTED;
}

static int join(const char *ssid, long sn, const char *pw, long pn) {
    struct wifi_join j = { 0 };
    if (sn < 1 || sn > 32) { eprint("wifi: a network name has 1 to 32 bytes\n"); return -1; }
    if (pn && (pn < 8 || pn > 64)) { eprint("wifi: a WPA2 password has 8 to 63 characters\n"); return -1; }
    j.ssid_len = sn; j.password_len = pn;
    cpy(j.ssid, ssid, sn); cpy(j.password, pw, pn);
    long r = ioctl(dev, WIFI_CONNECT, &j);
    if (r < 0) { eprint("wifi: connect: "); eprint(strerror(r)); eprint("\n"); return -1; }
    return 0;
}

/* Wait for the connection: 0, or 1 once it looks hopeless. */
static int wait_connected(void) {
    struct wifi_status s;
    for (int i = 0; i < 300; i++) {
        struct timespec t = { 0, 100000000 };
        nanosleep(&t);
        if (ioctl(dev, WIFI_STATUS, &s) < 0) return 1;
        if (s.state == WIFI_CONNECTED) return 0;
        /* (the first look at it may come before the radio's thread has begun) */
        if (i > 5 && (s.state == WIFI_IDLE || (s.state == WIFI_SEARCHING && !s.scanning && s.error[0]))) return 1;
    }
    return 1;
}

static long load(void) {
    int fd = open(CONF, O_RDONLY, 0);
    if (fd < 0) return 0;
    long n = 0, r;
    while (n < (long)sizeof conf && (r = read(fd, conf + n, sizeof conf - n)) > 0) n += r;
    close(fd);
    return n;
}

/* The line at conf + at: its end, and its tab (or the end). */
static long line(long n, long at, long *tab) {
    long e = at;
    *tab = -1;
    while (e < n && conf[e] != '\n') { if (conf[e] == '\t' && *tab < 0) *tab = e; e++; }
    if (*tab < 0) *tab = e;
    return e;
}

/* Write the configuration without network `ssid`, and with it in front if `pw`. */
static void save(const char *ssid, long sn, const char *pw) {
    long n = load(), tab;
    for (long i = 0; i < sn; i++) if (ssid[i] == '\t' || ssid[i] == '\n') { eprint("wifi: can't keep a name with a tab or newline in it\n"); return; }
    int fd = open(CONF ".new", O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) { eprint("wifi: " CONF ".new: "); eprint(strerror(fd)); eprint("\n"); return; }
    long bad = 0;
    if (pw) { bad |= write(fd, ssid, sn) != sn; bad |= write(fd, "\t", 1) != 1; bad |= write(fd, pw, strlen(pw)) != (long)strlen(pw); bad |= write(fd, "\n", 1) != 1; }
    for (long at = 0; at < n;) {
        long e = line(n, at, &tab);
        if (e > at && !(tab - at == sn && same(conf + at, ssid, sn))) { bad |= write(fd, conf + at, e - at) != e - at; bad |= write(fd, "\n", 1) != 1; }
        at = e + 1;
    }
    close(fd);
    long r = bad ? -28 : syscall3(82 /* rename */, CONF ".new", CONF, 0);
    if (r < 0) { eprint("wifi: " CONF ": "); eprint(strerror(r)); eprint("\n"); }
}

static int automatic(void) {
    long n = load(), tab, found = networks(1);
    long first = -1;
    for (long at = 0; at < n;) {
        long e = line(n, at, &tab);
        if (e > at) {
            if (first < 0) first = at;
            for (long i = 0; i < found; i++)
                if (nets[i].ssid_len == tab - at && same(nets[i].ssid, conf + at, tab - at)) { first = at; goto go; }
        }
        at = e + 1;
    }
    if (first < 0) return 0; /* none saved */
go: /* none in range: keep looking for the last one used */
    ;
    long e = line(n, first, &tab);
    return join(conf + first, tab - first, tab < e ? conf + tab + 1 : "", tab < e ? e - tab - 1 : 0) < 0;
}

/* The password, from the terminal without echo. */
static char *ask(void) {
    static char b[80];
    unsigned int t[15], q[15];
    int tty = syscall3(SYS_ioctl, 0, 0x5401, t) == 0;
    if (tty) { cpy(q, t, sizeof t); q[3] &= ~8u; ioctl(0, 0x5402, q); print("Password: "); }
    long n = 0;
    char c;
    while (read(0, &c, 1) == 1 && c != '\n' && c != '\r') if (n < 79) b[n++] = c;
    b[n] = 0;
    if (tty) { ioctl(0, 0x5402, t); print("\n"); }
    return b;
}

int main(int argc, char **argv) {
    const char *cmd = argc > 1 ? argv[1] : "status";
    if (argc == 3 && streq(cmd, "forget")) { save(argv[2], strlen(argv[2]), 0); return 0; }
    if (streq(cmd, "auto") && load() == 0) return 0;
    /* At boot the radio may still be loading its firmware. */
    for (int i = 0; (dev = open("/dev/wifi0", O_RDWR, 0)) < 0 && streq(cmd, "auto") && i < 100; i++) { struct timespec t = { 0, 100000000 }; nanosleep(&t); }
    if (dev < 0) { eprint(dev == -2 ? "wifi: no WiFi adapter that Kellos supports\n" : "wifi: /dev/wifi0: permission denied\n"); return 1; }
    if (argc <= 2 && streq(cmd, "status")) return status();
    if (argc == 2 && streq(cmd, "scan")) return scan();
    if (argc == 2 && streq(cmd, "auto")) return automatic();
    if (argc == 2 && streq(cmd, "off")) return ioctl(dev, WIFI_DISCONNECT, 0) < 0;
    if ((argc == 3 || argc == 4) && streq(cmd, "connect")) {
        const char *ssid = argv[2];
        long sn = strlen(ssid);
        int need = 1;
        long n = networks(1);
        for (long i = 0; i < n; i++) if (nets[i].ssid_len == sn && same(nets[i].ssid, ssid, sn)) { need = nets[i].security != WIFI_OPEN; break; }
        const char *pw = argc == 4 ? argv[3] : need ? ask() : "";
        if (join(ssid, sn, pw, strlen(pw)) < 0) return 1;
        int bad = wait_connected();
        status();
        if (!bad) save(ssid, sn, pw);
        return bad;
    }
    eprint("usage: wifi [status]                    show the connection\n"
           "       wifi scan                        list the networks in range\n"
           "       wifi connect NAME [PASSWORD]     join one (asks for the password), and remember it\n"
           "       wifi off                         disconnect\n"
           "       wifi forget NAME                 don't join it at boot any more\n");
    return 2;
}
