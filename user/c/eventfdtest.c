/* eventfd(2): counter semantics (read returns and zeroes it; EFD_SEMAPHORE returns 1
 * at a time), EAGAIN on an empty non-blocking one, EINVAL on short buffers and on
 * 2^64-1, poll readiness, and a blocked reader woken by a write from another process
 * (after fork both share the file). */
#include "sys.h"

#define SYS_eventfd2 290
#define SYS_poll 7
#define EFD_SEMAPHORE 1
#define EFD_NONBLOCK 0x800
#define EFD_CLOEXEC 0x80000
#define EAGAIN 11
#define EINVAL 22
#define POLLIN 1
#define POLLOUT 4

struct pollfd { int fd; short events, revents; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("eventfdtest: FAIL "); print(what); print("\n"); fails++; }
}
static long efd(unsigned init, int flags) { return syscall3(SYS_eventfd2, init, flags, 0); }
static long put(int fd, unsigned long v) { return write(fd, &v, 8); }
static unsigned long got;
static long take(int fd) { got = ~0UL; return read(fd, &got, 8); }
static short revents(int fd) {
    struct pollfd p = { fd, POLLIN | POLLOUT, 0 };
    return syscall3(SYS_poll, &p, 1, 0) < 0 ? -1 : p.revents;
}
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }

int main(void) {
    int fd = efd(5, EFD_NONBLOCK | EFD_CLOEXEC);
    check("eventfd2", fd >= 0);
    check("initial value read and zeroed", take(fd) == 8 && got == 5);
    check("empty non-blocking read: EAGAIN", take(fd) == -EAGAIN);
    check("poll on empty: writable only", revents(fd) == POLLOUT);
    check("writes add", put(fd, 3) == 8 && put(fd, 4) == 8);
    check("poll: readable", revents(fd) == (POLLIN | POLLOUT));
    check("sum read", take(fd) == 8 && got == 7);
    check("short read: EINVAL", read(fd, &got, 4) == -EINVAL);
    check("write of 2^64-1: EINVAL", put(fd, ~0UL) == -EINVAL);
    check("fill to the max", put(fd, ~0UL - 1) == 8);
    check("full: write EAGAIN", put(fd, 1) == -EAGAIN);
    check("full: poll readable, not writable", revents(fd) == POLLIN);
    check("drain", take(fd) == 8 && got == ~0UL - 1);
    check("bad flags: EINVAL", efd(0, 0x40) == -EINVAL);
    close(fd);

    int s = efd(2, EFD_SEMAPHORE | EFD_NONBLOCK);
    check("semaphore: 1", take(s) == 8 && got == 1);
    check("semaphore: 1 again", take(s) == 8 && got == 1);
    check("semaphore: empty", take(s) == -EAGAIN);
    close(s);

    /* A blocking read woken by another process's write. */
    int b = efd(0, 0);
    long pid = fork();
    if (pid == 0) {
        sleep_ms(50);
        put(b, 42);
        exit(0);
    }
    check("blocked read woken by the child's write", take(b) == 8 && got == 42);
    int st;
    wait4(pid, &st, 0, 0);
    close(b);

    if (fails) return 1;
    print("all eventfd tests passed\n");
    return 0;
}
