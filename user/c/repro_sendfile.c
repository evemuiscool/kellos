/* Trinity regression (fuzz/bugs/trinity: unkillable in sendfile): sendfile from
 * /dev/zero to /dev/null with a huge count copied 64 KiB at a time until the count ran
 * out (never, for 2^62 bytes): the task could not be killed and its CPU was gone.
 * read/write of a big buffer had the same loop. Now one call moves at most 2 GiB less
 * a page (Linux's MAX_RW_COUNT), and the copy loops give up the CPU when asked and stop
 * on SIGKILL. Passes if children stuck in such calls die promptly on SIGKILL. */
#include "sys.h"

#define SYS_sendfile 40

static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, ms % 1000 * 1000000 }; nanosleep(&t); }

/* Fork a child running `mode` forever, let it get into the call, kill it: ms taken. */
static long kill_time(int mode) {
    long child = fork();
    if (child == 0) {
        int zero = open("/dev/zero", O_RDONLY, 0), null = open("/dev/null", O_WRONLY, 0);
        if (mode == 0) {
            for (;;) syscall6(SYS_sendfile, null, zero, 0, 1L << 62, 0, 0);
        } else {
            /* 64 MiB buffer, read whole; a 2^40 length (clamped by the mapping check)
             * used to be the same unbounded loop. */
            unsigned long len = 64 << 20;
            char *p = mmap(0, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            for (;;) read(zero, p, len);
        }
    }
    sleep_ms(200);
    long t0 = now_ms();
    kill(child, SIGKILL);
    int st = 0;
    wait4(child, &st, 0, 0);
    return now_ms() - t0;
}

int main(void) {
    long a = kill_time(0), b = kill_time(1);
    print("repro_sendfile: sendfile child killed in "); print_num(a);
    print(" ms, read child in "); print_num(b); print(" ms\n");
    /* Return value check: asking for more than MAX_RW_COUNT moves exactly that much. */
    int zero = open("/dev/zero", O_RDONLY, 0), null = open("/dev/null", O_WRONLY, 0);
    long n = syscall6(SYS_sendfile, null, zero, 0, 1L << 62, 0, 0);
    print("repro_sendfile: sendfile(2^62) = "); print_num(n); print("\n");
    if (a > 2000 || b > 2000 || n != 0x7ffff000) { print("repro_sendfile: FAILED\n"); return 1; }
    print("repro_sendfile: ok\n");
    return 0;
}
