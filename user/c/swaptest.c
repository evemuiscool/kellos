/* Swap: use more anonymous memory than the machine has, and check every byte comes
 * back. swaptest <MiB> [forks]
 *   1. map <MiB>, mlock its first 16 MiB, write a pattern to every page, read it all
 *      back (twice); the locked pages must all have stayed in memory (mincore);
 *   2. fork children (pages swapped out at fork time are shared by swap entry): each
 *      checks the pattern, rewrites half the pages with its own, checks both halves,
 *      exits; the parent's pages must be unchanged;
 *   3. with a path, swapoff it (its pages must come back into memory, pushing others
 *      out to the remaining swap) and check everything again;
 *   4. mremap the region (moving it): swapped-out pages must move with it.
 * swaptest <MiB> [forks] [swapoff-path]
 * Prints "swaptest ok" on success. */
#include "sys.h"

#define SYS_mremap 25
#define SYS_swapoff 168
#define SYS_mlock 149
#define SYS_mincore 27
#define LOCKED (16UL << 20)
#define MREMAP_MAYMOVE 1
#define PAGE 4096UL

static unsigned long pat(unsigned long page, unsigned long word, unsigned long seed) {
    unsigned long x = page * 0x9E3779B97F4A7C15UL ^ word * 0xBF58476D1CE4E5B9UL ^ seed;
    return x ^ (x >> 29);
}

static void fill(unsigned long *m, unsigned long pages, unsigned long from, unsigned long step, unsigned long seed) {
    for (unsigned long p = from; p < pages; p += step)
        for (unsigned long w = 0; w < PAGE / 8; w += 64) m[p * (PAGE / 8) + w] = pat(p, w, seed);
}

/* First bad page, or -1. */
static long check(unsigned long *m, unsigned long pages, unsigned long from, unsigned long step, unsigned long seed) {
    for (unsigned long p = from; p < pages; p += step)
        for (unsigned long w = 0; w < PAGE / 8; w += 64)
            if (m[p * (PAGE / 8) + w] != pat(p, w, seed)) return (long)p;
    return -1;
}

static long now_ms(void) {
    long ts[2];
    syscall3(228, 1, ts, 0); /* clock_gettime(CLOCK_MONOTONIC) */
    return ts[0] * 1000 + ts[1] / 1000000;
}
static long t0;
static void lap(const char *what) {
    long t = now_ms();
    print("swaptest: "); print(what); print(" ("); print_num(t - t0); print(" ms)\n");
    t0 = t;
}

static unsigned long atoul(const char *s) { unsigned long v = 0; while (*s >= '0' && *s <= '9') v = v * 10 + (*s++ - '0'); return v; }

static int fail(const char *what, long page) {
    print("swaptest: "); print(what); print(" at page "); print_num(page); print("\n");
    return 1;
}

int main(int argc, char **argv) {
    unsigned long mib = argc > 1 ? atoul(argv[1]) : 64;
    unsigned long forks = argc > 2 ? atoul(argv[2]) : 1;
    unsigned long len = mib << 20, pages = len / PAGE;
    unsigned long *m = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if ((long)m < 0) { print("swaptest: mmap failed\n"); return 2; }
    if (len > LOCKED && syscall3(SYS_mlock, m, LOCKED, 0) != 0) { print("swaptest: mlock failed\n"); return 8; }
    t0 = now_ms();
    fill(m, pages, 0, 1, 1);
    lap("written");
    for (int r = 0; r < 2; r++) {
        long bad = check(m, pages, 0, 1, 1);
        if (bad >= 0) return fail("pattern lost", bad);
        lap("read back");
    }
    print("swaptest: "); print_num(mib); print(" MiB written and read back twice\n");
    if (len > LOCKED) {
        static unsigned char vec[LOCKED / PAGE];
        if (syscall3(SYS_mincore, m, LOCKED, vec) != 0) { print("swaptest: mincore failed\n"); return 8; }
        for (unsigned long i = 0; i < LOCKED / PAGE; i++)
            if (!(vec[i] & 1)) return fail("mlocked page not resident", i);
        print("swaptest: mlocked pages stayed in memory\n");
    }

    for (unsigned long f = 0; f < forks; f++) {
        long pid = fork();
        if (pid < 0) { print("swaptest: fork failed\n"); return 3; }
        if (pid == 0) {
            long bad = check(m, pages, 0, 1, 1);
            if (bad >= 0) exit(fail("child: inherited pattern lost", bad));
            fill(m, pages, f & 1, 2, 100 + f);
            bad = check(m, pages, f & 1, 2, 100 + f);
            if (bad >= 0) exit(fail("child: own pattern lost", bad));
            bad = check(m, pages, 1 - (f & 1), 2, 1);
            if (bad >= 0) exit(fail("child: untouched half lost", bad));
            exit(0);
        }
        int st = 0;
        wait4(pid, &st, 0, 0);
        if (st != 0) { print("swaptest: child failed\n"); return 4; }
        long bad = check(m, pages, 0, 1, 1);
        if (bad >= 0) return fail("parent: pattern changed by a child", bad);
        lap("child done, parent checked");
    }
    print("swaptest: "); print_num(forks); print(" children ok\n");

    if (argc > 3) {
        long r = syscall3(SYS_swapoff, argv[3], 0, 0);
        if (r != 0) { print("swaptest: swapoff failed: "); print_num(-r); print("\n"); return 7; }
        long bad = check(m, pages, 0, 1, 1);
        if (bad >= 0) return fail("pattern lost after swapoff", bad);
        print("swaptest: swapoff "); print(argv[3]); print(" ok\n");
    }

    /* Grow by a page with MAYMOVE: something sits right after it, or the kernel moves it
     * anyway; either way the contents must be intact. */
    /* munlock first: the locked part is a VMA of its own, and mremap takes one VMA. */
    if (len > LOCKED && syscall3(150, m, LOCKED, 0) != 0) { print("swaptest: munlock failed\n"); return 8; }
    unsigned long *n = (unsigned long *)syscall6(SYS_mremap, (long)m, len, len + PAGE, MREMAP_MAYMOVE, 0, 0);
    if ((long)n < 0) { print("swaptest: mremap failed\n"); return 5; }
    lap("mremap");
    long bad = check(n, pages, 0, 1, 1);
    if (bad >= 0) return fail("pattern lost after mremap", bad);
    lap("checked after mremap");
    if (munmap(n, len + PAGE) != 0) { print("swaptest: munmap failed\n"); return 6; }
    print("swaptest ok\n");
    return 0;
}
