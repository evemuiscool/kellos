/* Mouse input from user space (tests/mouse.rs drives it; QEMU's mice are moved over QMP).
 *
 *   mousetest info DEV     evdev ioctls: version, id, name, phys, uniq, bits, key state,
 *                          clock ids, grab; prints the values and ok/FAIL lines
 *   mousetest ev DEV       read events (blocking) until BTN_MIDDLE is released; prints
 *                          the sums: x, y, wheel, left/right presses and releases, frames
 *   mousetest mice [imps]  the same from /dev/input/mice (3-byte packets, or 4-byte after
 *                          the ImPS/2 knock): dx, dy (PS/2: +up), dz (+down), buttons
 *   mousetest poll DEV     O_NONBLOCK reads (EAGAIN), poll and select with and without
 *                          events, a too-small read (EINVAL), /dev/input/mice nonblocking
 *   mousetest hup DEV      block in read until the device is unplugged: ENODEV, POLLHUP
 *   mousetest keys DEV N [grab]  a keyboard: checks its bits, then reads until N key events
 *                          (EVIOCGRAB first with grab); prints them as key=CODE:VALUE
 *
 * The kernel knows a step is reached by counting open files on the device, so the modes
 * open a second file when they are ready for input. Exit status: number of failures. */
#include "sys.h"

#ifndef __i386__
#define SYS_poll 7
#define SYS_select 23
#endif
#define O_NONBLOCK 04000
#define POLLIN 1
#define POLLOUT 4
#define POLLERR 8
#define POLLHUP 0x10

#define EV_SYN 0
#define EV_KEY 1
#define EV_REL 2
#define EV_ABS 3
#define SYN_REPORT 0
#define SYN_DROPPED 3
#define REL_X 0
#define REL_Y 1
#define REL_WHEEL 8
#define BTN_LEFT 0x110
#define BTN_RIGHT 0x111
#define BTN_MIDDLE 0x112

#define IOC(dir, nr, size) (((unsigned long)(dir) << 30) | ((unsigned long)(size) << 16) | ('E' << 8) | (nr))
#define EVIOCGVERSION IOC(2, 0x01, 4)
#define EVIOCGID IOC(2, 0x02, 8)
#define EVIOCGNAME(len) IOC(2, 0x06, len)
#define EVIOCGPHYS(len) IOC(2, 0x07, len)
#define EVIOCGUNIQ(len) IOC(2, 0x08, len)
#define EVIOCGKEY(len) IOC(2, 0x18, len)
#define EVIOCGBIT(ev, len) IOC(2, 0x20 + (ev), len)
#define EVIOCGRAB IOC(1, 0x90, 4)
#define EVIOCSCLOCKID IOC(1, 0xa0, 4)

struct input_event { long sec, usec; unsigned short type, code; int value; };
struct pollfd { int fd; short events, revents; };

static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }
static long poll(struct pollfd *p, long n, long ms) { return syscall3(SYS_poll, p, n, ms); }
static long now_us(int clk) { struct timespec t; clock_gettime(clk, &t); return t.tv_sec * 1000000 + t.tv_nsec / 1000; }

static int fails;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL "); print(what); print("\n");
    if (!ok) fails++;
}
static void kv(const char *k, long v) { print(k); print("="); print_num(v); print(" "); }

/* Wait for input on fd (15 s at most). */
static int wait_in(int fd) {
    struct pollfd p = { fd, POLLIN, 0 };
    long r = poll(&p, 1, 15000);
    if (r != 1) { print("timeout waiting for input\n"); return 0; }
    return 1;
}

static int bit(const unsigned char *b, int n) { return (b[n / 8] >> (n % 8)) & 1; }

static int info(const char *dev) {
    int fd = open(dev, O_RDONLY, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    int ver = 0;
    check("EVIOCGVERSION", ioctl(fd, EVIOCGVERSION, &ver) == 0 && ver == 0x010001);
    unsigned short id[4] = { 0 };
    check("EVIOCGID", ioctl(fd, EVIOCGID, id) == 0);
    print("id "); kv("bus", id[0]); kv("vendor", id[1]); kv("product", id[2]); kv("version", id[3]); print("\n");
    char name[256];
    long n = ioctl(fd, EVIOCGNAME(sizeof name), name);
    check("EVIOCGNAME returns the length with the NUL", n > 1 && n == (long)strlen(name) + 1);
    print("name="); print(name); print("\n");
    char small[4];
    check("EVIOCGNAME cut to the buffer", ioctl(fd, EVIOCGNAME(sizeof small), small) == 4);
    char phys[64];
    check("EVIOCGPHYS", ioctl(fd, EVIOCGPHYS(sizeof phys), phys) > 0);
    print("phys="); print(phys); print("\n");
    check("EVIOCGUNIQ: ENOENT", ioctl(fd, EVIOCGUNIQ(sizeof phys), phys) == -2);
    unsigned char evbits[8] = { 0 }, keys[96] = { 0 }, rels[8] = { 0 }, abs[8] = { 0xff };
    check("EVIOCGBIT(0) is 8 bytes", ioctl(fd, EVIOCGBIT(0, sizeof evbits), evbits) == 8);
    check("EV_SYN, EV_KEY, EV_REL; no EV_ABS", bit(evbits, EV_SYN) && bit(evbits, EV_KEY) && bit(evbits, EV_REL) && !bit(evbits, EV_ABS));
    check("EVIOCGBIT(EV_KEY) is 96 bytes", ioctl(fd, EVIOCGBIT(EV_KEY, sizeof keys), keys) == 96);
    check("BTN_LEFT, BTN_RIGHT, BTN_MIDDLE", bit(keys, BTN_LEFT) && bit(keys, BTN_RIGHT) && bit(keys, BTN_MIDDLE));
    check("no keyboard keys", !bit(keys, 30 /* KEY_A */));
    check("EVIOCGBIT(EV_KEY) cut to 4 bytes", ioctl(fd, EVIOCGBIT(EV_KEY, 4), keys) == 4);
    check("EVIOCGBIT(EV_REL)", ioctl(fd, EVIOCGBIT(EV_REL, sizeof rels), rels) == 8 && bit(rels, REL_X) && bit(rels, REL_Y));
    print("wheel="); print_num(bit(rels, REL_WHEEL)); print("\n");
    check("EVIOCGBIT(EV_ABS): empty", ioctl(fd, EVIOCGBIT(EV_ABS, sizeof abs), abs) == 8 && abs[0] == 0);
    unsigned char state[96]; state[0] = 0xff;
    check("EVIOCGKEY: nothing held", ioctl(fd, EVIOCGKEY(sizeof state), state) == 96 && state[34] == 0);
    int clk = 1;
    check("EVIOCSCLOCKID(CLOCK_MONOTONIC)", ioctl(fd, EVIOCSCLOCKID, &clk) == 0);
    clk = 99;
    check("EVIOCSCLOCKID(99): EINVAL", ioctl(fd, EVIOCSCLOCKID, &clk) == -22);
    check("unknown ioctl: EINVAL", ioctl(fd, IOC(2, 0x77, 4), &clk) == -22);
    int fd2 = open(dev, O_RDONLY, 0);
    check("EVIOCGRAB", ioctl(fd, EVIOCGRAB, (void *)1) == 0);
    check("EVIOCGRAB from another file: EBUSY", ioctl(fd2, EVIOCGRAB, (void *)1) == -16);
    check("ungrab by another file: EINVAL", ioctl(fd2, EVIOCGRAB, (void *)0) == -22);
    check("ungrab", ioctl(fd, EVIOCGRAB, (void *)0) == 0);
    close(fd2);
    close(fd);
    return fails;
}

/* Read events until BTN_MIDDLE is released. */
static int ev(const char *dev) {
    int fd = open(dev, O_RDONLY, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    int clk = 1; /* CLOCK_MONOTONIC: compared with clock_gettime below */
    ioctl(fd, EVIOCSCLOCKID, &clk);
    int ready = open(dev, O_RDONLY, 0); /* tells the kernel we're reading */
    long x = 0, y = 0, wheel = 0, ldown = 0, lup = 0, rdown = 0, rup = 0, frames = 0, events = 0, dropped = 0;
    int in_frame = 0, bad_time = 0, done = 0;
    long last = 0;
    struct input_event e[5];
    while (!done) {
        if (!wait_in(fd)) { fails++; break; }
        long n = read(fd, e, sizeof e);
        if (n <= 0 || n % (long)sizeof(struct input_event)) { print("bad read "); print_num(n); print("\n"); fails++; break; }
        long now = now_us(1);
        for (long i = 0; i < n / (long)sizeof(struct input_event); i++) {
            long t = e[i].sec * 1000000 + e[i].usec;
            if (t > now || t < now - 30000000 || t < last) bad_time++;
            last = t;
            events++;
            if (e[i].type == EV_SYN && e[i].code == SYN_REPORT) { frames++; in_frame = 0; continue; }
            if (e[i].type == EV_SYN && e[i].code == SYN_DROPPED) { dropped++; continue; }
            in_frame = 1;
            if (e[i].type == EV_REL && e[i].code == REL_X) x += e[i].value;
            if (e[i].type == EV_REL && e[i].code == REL_Y) y += e[i].value;
            if (e[i].type == EV_REL && e[i].code == REL_WHEEL) wheel += e[i].value;
            if (e[i].type == EV_KEY && e[i].code == BTN_LEFT) { if (e[i].value) ldown++; else lup++; }
            if (e[i].type == EV_KEY && e[i].code == BTN_RIGHT) { if (e[i].value) rdown++; else rup++; }
            if (e[i].type == EV_KEY && e[i].code == BTN_MIDDLE && e[i].value == 0) done = 1;
        }
    }
    kv("x", x); kv("y", y); kv("wheel", wheel); kv("left_down", ldown); kv("left_up", lup);
    kv("right_down", rdown); kv("right_up", rup); kv("dropped", dropped); print("\n");
    check("every read ends with a whole frame (SYN_REPORT)", !in_frame);
    check("frames and events", frames > 0 && events > frames);
    check("timestamps: CLOCK_MONOTONIC, recent, in order", bad_time == 0);
    close(ready);
    close(fd);
    return fails;
}

/* /dev/input/mice until the middle button is released. */
static int mice(int imps) {
    int fd = open("/dev/input/mice", O_RDWR, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    unsigned char b[8];
    int size = 3;
    if (imps) {
        static const unsigned char knock[] = { 0xf3, 200, 0xf3, 100, 0xf3, 80 };
        check("write the ImPS/2 knock", write(fd, knock, sizeof knock) == sizeof knock);
        check("only the last ACK is read", read(fd, b, sizeof b) == 1 && b[0] == 0xfa);
        unsigned char getid = 0xf2;
        write(fd, &getid, 1);
        check("GET ID: ACK, 3", read(fd, b, sizeof b) == 2 && b[0] == 0xfa && b[1] == 3);
        size = 4;
    }
    int ready = open("/dev/input/mice", O_RDONLY, 0);
    long dx = 0, dy = 0, dz = 0, packets = 0, left = 0, right = 0, sync_bad = 0;
    int was_middle = 0, prev = 0;
    for (;;) {
        if (!wait_in(fd)) { fails++; break; }
        long n = read(fd, b, size);
        if (n != size) { print("short packet "); print_num(n); print("\n"); fails++; break; }
        packets++;
        if (!(b[0] & 8)) sync_bad++;
        dx += (b[0] & 0x10) ? (long)b[1] - 256 : b[1];
        dy += (b[0] & 0x20) ? (long)b[2] - 256 : b[2];
        if (size == 4) dz += (signed char)b[3];
        if ((b[0] & 1) && !(prev & 1)) left++;
        if ((b[0] & 2) && !(prev & 2)) right++;
        prev = b[0];
        if (b[0] & 4) was_middle = 1;
        else if (was_middle) break;
    }
    kv("dx", dx); kv("dy", dy); kv("dz", dz); kv("left", left); kv("right", right); kv("packets", packets); print("\n");
    check("bit 3 set in every first byte", sync_bad == 0);
    close(ready);
    close(fd);
    return fails;
}

static int pollmode(const char *dev) {
    int fd = open(dev, O_RDONLY | O_NONBLOCK, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    struct input_event e[4];
    check("nonblocking read with nothing queued: EAGAIN", read(fd, e, sizeof e) == -11);
    check("read into less than one record: EINVAL", read(fd, e, 10) == -22);
    struct pollfd p = { fd, POLLIN | POLLOUT, 0 };
    check("poll with nothing queued: POLLOUT only", poll(&p, 1, 0) == 1 && p.revents == POLLOUT);
    p.events = POLLIN;
    check("poll(POLLIN, 0 ms): nothing", poll(&p, 1, 0) == 0);
    unsigned long set[16] = { 0 };
    set[fd / 64] |= 1UL << (fd % 64);
    long tv[2] = { 0, 0 };
    check("select with nothing queued: 0", syscall6(SYS_select, fd + 1, (long)set, 0, 0, (long)tv, 0) == 0);
    int m = open("/dev/input/mice", O_RDONLY | O_NONBLOCK, 0);
    unsigned char b[3];
    check("/dev/input/mice nonblocking, nothing: EAGAIN", read(m, b, 3) == -11);
    struct pollfd pm = { m, POLLIN, 0 };
    check("/dev/input/mice poll: nothing", poll(&pm, 1, 0) == 0);
    int ready = open(dev, O_RDONLY, 0); /* the kernel moves the mouse now */
    p.revents = 0;
    long r = poll(&p, 1, 15000);
    check("poll wakes up for the motion", r == 1 && (p.revents & POLLIN));
    set[fd / 64] |= 1UL << (fd % 64);
    tv[0] = 5;
    check("select says readable", syscall6(SYS_select, fd + 1, (long)set, 0, 0, (long)tv, 0) == 1 && (set[0] >> fd & 1));
    long n = read(fd, e, sizeof e);
    check("read returns whole records", n > 0 && n % 24 == 0);
    check("/dev/input/mice got the motion too", poll(&pm, 1, 5000) == 1 && read(m, b, 3) == 3 && (b[0] & 8));
    /* Drain; then empty again. */
    while (read(fd, e, sizeof e) > 0) {}
    check("drained: EAGAIN again", read(fd, e, sizeof e) == -11);
    close(ready);
    close(m);
    close(fd);
    return fails;
}

static long num(const char *s) { long v = 0; while (*s >= '0' && *s <= '9') v = v * 10 + (*s++ - '0'); return v; }

static int keys(const char *dev, long want, int grab) {
    int fd = open(dev, O_RDONLY, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    unsigned char evbits[8] = { 0 }, kb[96] = { 0 };
    ioctl(fd, EVIOCGBIT(0, sizeof evbits), evbits);
    check("keyboard: EV_KEY, no EV_REL", bit(evbits, EV_KEY) && !bit(evbits, EV_REL));
    ioctl(fd, EVIOCGBIT(EV_KEY, sizeof kb), kb);
    check("KEY_A, KEY_UP, KEY_F12; no BTN_LEFT", bit(kb, 30) && bit(kb, 103) && bit(kb, 88) && !bit(kb, BTN_LEFT));
    if (grab) check("EVIOCGRAB", ioctl(fd, EVIOCGRAB, (void *)1) == 0);
    int ready = open(dev, O_RDONLY, 0);
    long got = 0;
    int in_frame = 0;
    struct input_event e[8];
    while (got < want) {
        if (!wait_in(fd)) { fails++; break; }
        long n = read(fd, e, sizeof e);
        if (n <= 0) { print("bad read\n"); fails++; break; }
        for (long i = 0; i < n / (long)sizeof(struct input_event); i++) {
            if (e[i].type == EV_SYN) { in_frame = 0; continue; }
            in_frame = 1;
            if (e[i].type == EV_KEY && got < want) {
                print("key="); print_num(e[i].code); print(":"); print_num(e[i].value); print(" ");
                got++;
            }
        }
    }
    print("\n");
    check("whole frames", !in_frame);
    if (grab) check("ungrab", ioctl(fd, EVIOCGRAB, (void *)0) == 0);
    close(ready);
    close(fd);
    return fails;
}

static int hup(const char *dev) {
    int fd = open(dev, O_RDONLY, 0);
    if (fd < 0) { print("open failed\n"); return 1; }
    int ready = open(dev, O_RDONLY, 0);
    struct input_event e[4];
    long n;
    /* Events from before the unplug (the release of held buttons) may come first. */
    while ((n = read(fd, e, sizeof e)) > 0) {}
    check("read after unplug: ENODEV", n == -19);
    struct pollfd p = { fd, POLLIN, 0 };
    check("poll after unplug: POLLHUP", poll(&p, 1, 0) == 1 && (p.revents & POLLHUP));
    check("ioctl after unplug: ENODEV", ioctl(fd, EVIOCGID, e) == -19);
    close(ready);
    close(fd);
    check("opening it again fails", open(dev, O_RDONLY, 0) < 0);
    return fails;
}

int main(int argc, char **argv) {
    if (argc >= 3 && streq(argv[1], "info")) return info(argv[2]);
    if (argc >= 3 && streq(argv[1], "ev")) return ev(argv[2]);
    if (argc >= 2 && streq(argv[1], "mice")) return mice(argc >= 3 && streq(argv[2], "imps"));
    if (argc >= 3 && streq(argv[1], "poll")) return pollmode(argv[2]);
    if (argc >= 3 && streq(argv[1], "hup")) return hup(argv[2]);
    if (argc >= 4 && streq(argv[1], "keys")) return keys(argv[2], num(argv[3]), argc >= 5 && streq(argv[4], "grab"));
    print("usage: mousetest info|ev|poll|hup DEV, mousetest mice [imps], mousetest keys DEV N [grab]\n");
    return 2;
}
