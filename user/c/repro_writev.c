/* Syzkaller regression: writev/pwritev summed the iovec lengths in a u64 without checking
 * them, so two huge ones panicked the kernel ("attempt to add with overflow"). Linux:
 * a negative length is EINVAL, and the total is cut to MAX_RW_COUNT.
 * Passes if every call returns Linux's answer and the kernel is still up. */
#include "sys.h"

#define SYS_readv 19
#define SYS_writev 20
#define SYS_preadv 295
#define SYS_pwritev 296
#define O_RDWR 2
#define O_CREAT 0100
#define EINVAL 22
#define EFAULT 14
#define BIG 0x7fffffffffffffffL

struct iov { void *base; unsigned long len; };

static int fails;
static void check(const char *what, int ok) {
    if (!ok) { print("repro_writev: FAIL "); print(what); print("\n"); fails++; }
}

int main(void) {
    static char buf[64] = "hello world";
    long fd = syscall6(SYS_open, (long)"/tmp/repro_writev", O_RDWR | O_CREAT, 0644, 0, 0, 0);
    check("open", fd >= 0);

    struct iov neg[2] = { { buf, 8 }, { buf, -1UL } };
    struct iov big[3] = { { buf, BIG }, { buf, BIG }, { buf, BIG } };
    struct iov good[2] = { { buf, 5 }, { buf + 5, 6 } };
    static const long nrs[4] = { SYS_readv, SYS_writev, SYS_preadv, SYS_pwritev };
    for (int i = 0; i < 4; i++) {
        check("negative length", syscall6(nrs[i], fd, (long)neg, 2, 0, 0, 0) == -EINVAL);
        /* Positive, but they overflow when added: cut, then the buffer is no good. */
        check("overflowing sum", syscall6(nrs[i], fd, (long)big, 3, 0, 0, 0) == -EFAULT);
    }
    check("preadv negative offset", syscall6(SYS_preadv, fd, (long)good, 2, -1, 0, 0) == -EINVAL);
    check("pwritev negative offset", syscall6(SYS_pwritev, fd, (long)good, 2, -1, 0, 0) == -EINVAL);
    check("pwritev", syscall6(SYS_pwritev, fd, (long)good, 2, 3, 0, 0) == 11);
    check("preadv", syscall6(SYS_preadv, fd, (long)good, 2, 3, 0, 0) == 11);

    if (fails) return 1;
    print("repro_writev: ok\n");
    return 0;
}
