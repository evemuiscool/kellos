/* Trinity regression (fuzz/bugs/trinity: mlockall populate): mlock of a MAP_SHARED
 * anonymous region larger than free memory. The child's populate used to fault every
 * page in one unpreemptible, unkillable loop, and once memory ran low every fault
 * rescanned the whole page-cache LRU (shared anonymous pages live there) with
 * interrupts off: the machine froze for minutes and SIGKILL had no effect.
 * Passes if the child dies promptly on SIGKILL (and the kernel doesn't panic freeing
 * that much memory when none is left), and if the parent's 10 ms sleeps never stall
 * for long meanwhile: system calls run with interrupts off, and the populate let none
 * in, so with the child on CPU 0 (which runs the kernel timers) every sleep's wakeup
 * waited ~5 s for the populate to end (fuzz/bugs/trinity 6a18be250f). */
#include "sys.h"

#define SYS_mlock 149
#define SYS_mlockall 151
#define MAP_SHARED 1
#define MAP_NORESERVE 0x4000

static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }

static long mem_total_kb(void) {
    char buf[512];
    int fd = open("/proc/meminfo", O_RDONLY, 0);
    long n = fd >= 0 ? read(fd, buf, sizeof buf - 1) : -1;
    if (fd >= 0) close(fd);
    if (n <= 0) return 1 << 20;
    buf[n] = 0;
    char *q = buf; /* "MemTotal:       NNN kB" */
    while (*q && (*q < '0' || *q > '9')) q++;
    return parse_num(q);
}

int main(int argc, char **argv) {
    int all = argc > 1 && streq(argv[1], "all");
    /* More than all of RAM: the populate can't finish, it has to run into low memory. */
    long total = mem_total_kb() * 1024;
    unsigned long len = (unsigned long)total + total / 2;
    char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if ((long)p < 0) { print("repro_mlock: mmap failed\n"); return 1; }
    long child = fork();
    if (child == 0) {
        long r = all ? syscall3(SYS_mlockall, 1 /* MCL_CURRENT */, 0, 0) : syscall3(SYS_mlock, p, len, 0);
        (void)r;
        exit(0); /* whatever mlock returned: the point is to be killable meanwhile */
    }
    /* Let it get deep into the populate (and into low memory), checking we still run. */
    long start = now_ms(), last = start, worst = 0;
    while (now_ms() - start < 3000) {
        struct timespec t = {0, 10 * 1000 * 1000};
        nanosleep(&t);
        long n = now_ms();
        if (n - last > 200) { print("repro_mlock: stall of "); print_num(n - last); print(" ms at +"); print_num(last - start); print(" ms\n"); }
        if (n - last > worst) worst = n - last;
        last = n;
    }
    long t0 = now_ms();
    kill(child, SIGKILL);
    int st = 0;
    wait4(child, &st, 0, 0);
    long dt = now_ms() - t0;
    munmap(p, len);
    print("repro_mlock: killed after "); print_num(dt); print(" ms, longest stall "); print_num(worst); print(" ms\n");
    if (dt > 2000) { print("repro_mlock: FAILED (kill)\n"); return 1; }
    if (worst > 500) { print("repro_mlock: FAILED (timers late)\n"); return 1; }
    print("repro_mlock: ok\n");
    return 0;
}
