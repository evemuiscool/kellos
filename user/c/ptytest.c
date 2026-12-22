/* Pseudo-terminals: /dev/ptmx, /dev/pts/N, the line discipline between them, window
 * size, sessions and controlling terminals (setsid, TIOCSCTTY, /dev/tty), ^C to the
 * foreground group, hangup when the master closes, EIO when the slaves have. */
#include "sys.h"

#define SYS_poll 7
#define SYS_setsid 112
#define SYS_getsid 124
#define O_NOCTTY 0400
#define O_NONBLOCK 04000
#define EIO 5
#define EAGAIN 11
#define EPERM 1
#define POLLIN 1
#define POLLOUT 4
#define POLLHUP 0x10
#define SIGHUP 1
#define TCGETS 0x5401
#define TCSETS 0x5402
#define TIOCSCTTY 0x540E
#define TIOCGPGRP 0x540F
#define TIOCGWINSZ 0x5413
#define TIOCSWINSZ 0x5414
#define FIONREAD 0x541B
#define TIOCGSID 0x5429
#define TIOCGPTN 0x80045430
#define TIOCSPTLCK 0x40045431
#define ICANON 02
#define ECHO 010

struct pollfd { int fd; short events, revents; };
struct termios { unsigned iflag, oflag, cflag, lflag; unsigned char line, cc[19]; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("ptytest: FAIL "); print(what); print("\n"); fails++; }
}
static long ioctl(int fd, unsigned long req, void *arg) { return syscall3(SYS_ioctl, fd, req, arg); }
static long setsid(void) { return syscall3(SYS_setsid, 0, 0, 0); }
static long getsid(long pid) { return syscall3(SYS_getsid, pid, 0, 0); }
static short revents(int fd) {
    struct pollfd p = { fd, POLLIN | POLLOUT, 0 };
    return syscall3(SYS_poll, &p, 1, 0) < 0 ? -1 : p.revents;
}
static int memeq(const char *a, const char *b, long n) { for (long i = 0; i < n; i++) if (a[i] != b[i]) return 0; return 1; }
/* Read what is there now (non-blocking) and compare. */
static int got(int fd, const char *want) {
    char buf[256];
    long n = 0, w = strlen(want);
    for (int tries = 0; tries < 50 && n < w; tries++) {
        long r = read(fd, buf + n, sizeof buf - n);
        if (r > 0) { n += r; continue; }
        struct timespec t = { 0, 2000000 };
        nanosleep(&t);
    }
    if (n != w || !memeq(buf, want, n)) {
        print("ptytest: read "); print_num(n); print(" bytes: [");
        write(1, buf, n); print("] wanted ["); print(want); print("]\n");
        return 0;
    }
    return 1;
}
static void name_of(char *p, unsigned n) {
    strcpy(p, "/dev/pts/");
    char d[12]; int i = 0;
    do { d[i++] = '0' + n % 10; n /= 10; } while (n);
    p += strlen(p);
    while (i) *p++ = d[--i];
    *p = 0;
}
/* A new pair: master non-blocking, slave opened. */
static int open_pair(int *slave, char *name) {
    int m = open("/dev/ptmx", O_RDWR | O_NOCTTY | O_NONBLOCK, 0);
    if (m < 0) return m;
    unsigned n = ~0u, unlock = 0;
    check("TIOCGPTN", ioctl(m, TIOCGPTN, &n) == 0 && n < 1024);
    name_of(name, n);
    check("slave locked until unlockpt", open(name, O_RDWR | O_NOCTTY, 0) == -EIO);
    check("TIOCSPTLCK 0", ioctl(m, TIOCSPTLCK, &unlock) == 0);
    *slave = open(name, O_RDWR | O_NOCTTY | O_NONBLOCK, 0);
    check("open slave", *slave >= 0);
    return m;
}

int main(void) {
    char name[32];
    int s, m = open_pair(&s, name);
    check("open /dev/ptmx", m >= 0);
    if (m < 0) { print("ptytest: no ptmx\n"); return 1; }
    struct stat st;
    check("slave node exists", stat(name, &st) == 0 && (st.st_rdev >> 8 & 0xfff) == 136);
    check("isatty both", isatty(m) && isatty(s));

    /* Canonical: a line at a time, echoed with \r\n; erase and kill. */
    check("nothing yet", read(s, name + 20, 1) == -EAGAIN);
    write(m, "hi\n", 3);
    check("slave reads the line", got(s, "hi\n"));
    check("master reads the echo", got(m, "hi\r\n"));
    write(m, "abx\x7f", 4);
    check("no line before newline", read(s, name + 20, 1) == -EAGAIN);
    write(m, "\n", 1);
    check("erase", got(s, "ab\n"));
    check("erase echo", got(m, "abx\b \b\r\n"));
    write(m, "junk\x15ok\r", 8);
    check("kill, and CR as newline", got(s, "ok\n"));
    got(m, "junk\b \b\b \b\b \b\b \bok\r\n");

    /* Output: ONLCR. */
    write(s, "a\nb", 3);
    check("ONLCR", got(m, "a\r\nb"));
    int q = -1;
    write(s, "xyz", 3);
    check("FIONREAD master", ioctl(m, FIONREAD, &q) == 0 && q == 3);
    got(m, "xyz");

    /* Raw mode, no echo. */
    struct termios t;
    check("TCGETS", ioctl(s, TCGETS, &t) == 0 && (t.lflag & ICANON));
    t.lflag &= ~(ICANON | ECHO);
    check("TCSETS", ioctl(s, TCSETS, &t) == 0);
    write(m, "q\x1b[A", 4);
    check("raw bytes", got(s, "q\x1b[A"));
    check("no echo", read(m, name + 20, 1) == -EAGAIN);
    t.lflag |= ICANON | ECHO;
    ioctl(s, TCSETS, &t);
    write(m, "\x04", 1);
    check("^D on an empty line: EOF", read(s, name + 20, 8) == 0);
    write(m, "ab\x04", 3);
    check("^D after text: the text", got(s, "ab"));
    got(m, "ab");

    /* Window size. */
    unsigned short ws[4] = { 0 }, ws2[4] = { 40, 132, 0, 0 };
    check("default size", ioctl(s, TIOCGWINSZ, ws) == 0 && ws[0] == 24 && ws[1] == 80);
    check("TIOCSWINSZ", ioctl(m, TIOCSWINSZ, ws2) == 0);
    check("size seen on the slave", ioctl(s, TIOCGWINSZ, ws) == 0 && ws[0] == 40 && ws[1] == 132);
    check("poll master: writable", revents(m) == POLLOUT);
    write(s, "!", 1);
    check("poll master: readable", revents(m) == (POLLIN | POLLOUT));
    got(m, "!");

    /* Opening the slave makes it a session leader's controlling terminal, unless O_NOCTTY. */
    long pid = fork();
    if (pid == 0) {
        setsid();
        int fd = open(name, O_RDWR | 0400 /* O_NOCTTY */, 0);
        if (fd < 0 || open("/dev/tty", O_RDWR, 0) != -6 /* ENXIO */) exit(1);
        if (open(name, O_RDWR, 0) < 0) exit(2);
        int sid = 0;
        if (open("/dev/tty", O_RDWR, 0) < 0) exit(3);
        if (ioctl(fd, TIOCGSID, &sid) != 0 || sid != getpid()) exit(4);
        exit(0);
    }
    int st0 = -1;
    wait4(pid, &st0, 0, 0);
    if (st0 != 0) { print("ptytest: opening child status "); print_num(st0); print("\n"); }
    check("open() gives a controlling terminal", st0 == 0);

    /* A session on the slave: /dev/tty is it; ^C kills the foreground group. */
    pid = fork();
    if (pid == 0) {
        if (setsid() != getpid()) exit(10);
        if (getsid(0) != getpid()) exit(11);
        int fd = open(name, O_RDWR, 0);
        if (ioctl(fd, TIOCSCTTY, 0) != 0) exit(12);
        int sid = 0, pg = 0;
        if (ioctl(fd, TIOCGSID, &sid) != 0 || sid != getpid()) exit(13);
        if (ioctl(fd, TIOCGPGRP, &pg) != 0 || pg != getpid()) exit(14);
        int tty = open("/dev/tty", O_RDWR, 0);
        if (tty < 0) exit(15);
        write(tty, "via-tty\n", 8);
        char c;
        read(tty, &c, 1); /* until ^C */
        exit(16);
    }
    check("child writes through /dev/tty", got(m, "via-tty\r\n"));
    struct timespec pause = { 0, 50000000 };
    nanosleep(&pause);
    write(m, "\x03", 1);
    int status = 0;
    wait4(pid, &status, 0, 0);
    if (!(WTERMSIG(status) == SIGINT)) { print("ptytest: session child status "); print_num(status); print("\n"); }
    check("^C killed the foreground group", WTERMSIG(status) == SIGINT);
    got(m, "^C");

    /* Slaves all closed: the master reads EIO and polls HUP. */
    close(s);
    check("master EIO after the slaves close", read(m, name + 20, 1) == -EIO);
    check("poll: HUP", (revents(m) & POLLHUP) != 0);
    close(m);
    check("slave node gone with the master", stat(name, &st) < 0);

    /* Hangup: the master closes under a session leader reading its terminal. */
    m = open_pair(&s, name);
    pid = fork();
    if (pid == 0) {
        close(m);
        setsid();
        int fd = open(name, O_RDWR, 0);
        ioctl(fd, TIOCSCTTY, 0);
        write(fd, "r", 1);
        char c;
        for (;;) if (read(fd, &c, 1) <= 0) exit(20);
    }
    close(s);
    check("child ready", got(m, "r"));
    close(m);
    wait4(pid, &status, 0, 0);
    check("hangup: SIGHUP", WTERMSIG(status) == SIGHUP);

    if (fails) { print("ptytest: "); print_num(fails); print(" failures\n"); return 1; }
    print("all pty tests passed\n");
    return 0;
}
