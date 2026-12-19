/* Syzkaller regression: an empty write to a full pipe (also from writev) waited for 0 bytes
 * of room, got it at once, and looped forever with interrupts off. Linux: an empty write to a pipe returns 0.
 * Passes if every call returns Linux's answer (a broken kernel hangs). */
#include "sys.h"

#define SYS_writev 20
#define CAPACITY 65536

struct iov { void *base; unsigned long len; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("repro_pipefull: FAIL "); print(what); print("\n"); fails++; }
}

int main(void) {
    static char buf[CAPACITY];
    int p[2];
    check("pipe", syscall3(SYS_pipe, p, 0, 0) == 0);
    struct iov v[3] = { { buf, CAPACITY }, { buf, 0 }, { buf, 0 } };
    check("writev filling the pipe", syscall3(SYS_writev, p[1], v, 3) == CAPACITY);
    check("empty write", write(p[1], buf, 0) == 0);
    check("empty writev", syscall3(SYS_writev, p[1], v + 1, 2) == 0);
    check("the data is still there", read(p[0], buf, CAPACITY) == CAPACITY);

    if (fails) return 1;
    print("repro_pipefull: ok\n");
    return 0;
}
