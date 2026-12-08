/* futex(2): EAGAIN on a changed word, relative and absolute timeouts, EINTR from a
 * signal, and FUTEX_WAKE across processes sharing a page (a shared futex, keyed by
 * physical address: after fork the page is shared until someone writes it). */
#include "sys.h"

#define SYS_futex 202
#define FUTEX_WAIT 0
#define FUTEX_WAKE 1
#define FUTEX_WAIT_BITSET 9
#define FUTEX_PRIVATE 128

__asm__(".text\n.global restore_rt\nrestore_rt:\n mov $15, %eax\n syscall\n");
void restore_rt(void);
struct ksigaction { void (*handler)(int); unsigned long flags; void (*restorer)(void); unsigned long mask; };
static volatile int alarms;
static void on_alarm(int sig) { alarms++; }

static long futex(volatile int *w, int op, int val, const struct timespec *ts, int val3) {
    return syscall6(SYS_futex, (long)w, op, val, (long)ts, 0, val3);
}
static long now_ms(void) { struct timespec t; clock_gettime(1, &t); return t.tv_sec * 1000 + t.tv_nsec / 1000000; }
static void sleep_ms(long ms) { struct timespec t = { ms / 1000, (ms % 1000) * 1000000 }; nanosleep(&t); }
static void itimer_ms(long ms) { long v[4] = { 0, 0, ms / 1000, (ms % 1000) * 1000 }; syscall3(38, 0, v, 0); }

/* The shared futex word lives alone on its page: nobody writes that page after fork. */
static volatile int shared_page[1024] __attribute__((aligned(4096)));
static volatile int priv_word;

static int fails;
static void check(const char *what, int ok) {
    print(ok ? "ok   " : "FAIL "); print(what); print("\n");
    if (!ok) fails++;
}

int main(void) {
    priv_word = 5;
    check("FUTEX_WAIT on a changed word: EAGAIN", futex(&priv_word, FUTEX_WAIT | FUTEX_PRIVATE, 4, 0, 0) == -11);
    check("FUTEX_WAKE with no waiters: 0", futex(&priv_word, FUTEX_WAKE | FUTEX_PRIVATE, 1, 0, 0) == 0);
    check("unaligned address: EINVAL", futex((volatile int *)((char *)&priv_word + 1), FUTEX_WAKE, 1, 0, 0) == -22);

    long t0 = now_ms();
    struct timespec rel = { 0, 60 * 1000000 };
    long r = futex(&priv_word, FUTEX_WAIT | FUTEX_PRIVATE, 5, &rel, 0);
    long dt = now_ms() - t0;
    check("relative timeout: ETIMEDOUT after >= 60 ms", r == -110 && dt >= 60 && dt < 1000);

    struct timespec abs; clock_gettime(1, &abs);
    abs.tv_nsec += 40 * 1000000;
    if (abs.tv_nsec >= 1000000000) { abs.tv_sec++; abs.tv_nsec -= 1000000000; }
    t0 = now_ms();
    r = futex(&priv_word, FUTEX_WAIT_BITSET | FUTEX_PRIVATE, 5, &abs, -1);
    dt = now_ms() - t0;
    check("FUTEX_WAIT_BITSET absolute timeout: ETIMEDOUT after >= 40 ms", r == -110 && dt >= 39 && dt < 1000);

    struct ksigaction a = { on_alarm, 0x04000000, restore_rt, 0 };
    syscall6(13, 14, (long)&a, 0, 8, 0, 0);
    itimer_ms(50);
    r = futex(&priv_word, FUTEX_WAIT | FUTEX_PRIVATE, 5, 0, 0);
    check("signal with a handler interrupts FUTEX_WAIT: EINTR", r == -4 && alarms == 1);

    /* Shared: three children wait on the same physical word; the parent wakes them. */
    shared_page[0] = 0;
    long kids[3];
    for (int i = 0; i < 3; i++) {
        kids[i] = fork();
        if (kids[i] == 0) {
            long rr = futex(&shared_page[0], FUTEX_WAIT, 0, 0, 0);
            exit(rr == 0 ? 0 : 1);
        }
    }
    int woken = 0;
    for (int tries = 0; woken < 3 && tries < 300; tries++) {
        sleep_ms(10);
        woken += futex(&shared_page[0], FUTEX_WAKE, 1, 0, 0);
    }
    check("FUTEX_WAKE across fork wakes each shared waiter once", woken == 3);
    int ok = 1;
    for (int i = 0; i < 3; i++) { int st = -1; wait4(kids[i], &st, 0, 0); ok &= WIFEXITED(st) && WEXITSTATUS(st) == 0; }
    check("woken children saw FUTEX_WAIT return 0", ok);

    /* Wake-count: two waiters, wake(1) then wake(10). */
    for (int i = 0; i < 2; i++) {
        kids[i] = fork();
        if (kids[i] == 0) exit(futex(&shared_page[0], FUTEX_WAIT, 0, 0, 0) == 0 ? 0 : 1);
    }
    sleep_ms(300);
    long w1 = futex(&shared_page[0], FUTEX_WAKE, 1, 0, 0);
    long w2 = futex(&shared_page[0], FUTEX_WAKE, 10, 0, 0);
    for (int i = 0; i < 2; i++) { int st; wait4(kids[i], &st, 0, 0); }
    check("FUTEX_WAKE honours its count (1, then the rest)", w1 == 1 && w2 == 1);

    print(fails ? "FUTEX TESTS FAILED\n" : "all futex tests passed\n");
    return fails;
}
